# Configuration reference

`wt` first reads a user TOML file, resolved in this order:

1. `$WT_CONFIG` (explicit path override)
2. `$XDG_CONFIG_HOME/wt/config.toml`
3. `~/.config/wt/config.toml`

It then searches from the current directory upward for the nearest `.wt.toml` and recursively merges that repository config over the user config. This lets one user config hold personal defaults while each repository supplies its own clone, worktree root, trunk branch, integrations, actions, and other overrides. Run `wt` from within the repository you want to manage.

If that search finds no file in a linked Git worktree, `wt` reads its `.git`
pointer and Git `commondir` file. It then checks the main clone for `.wt.toml`.
This also works from subdirectories and when the repository config is ignored
by Git. It does not require inherited environment variables or global paths.
An explicit `$WT_REPO_CONFIG` or a config found by the parent-directory search
has priority. A nested Git repository does not use the outer worktree's Git
link. Bare repositories and separate Git directories require the usual config
file or explicit selection.

`wt init [directory]` creates that repository file without requiring an
already-valid wt config. Pass `--primary codex`, `--primary pi`, `--primary opencode`, or
`--primary claude` to set a repository coding-agent default; omitting the flag
preserves inheritance from the user config. It derives a readable repository id from the config
directory (`~/Code/your-repo` → `code-your-repo`). That id partitions the
global durable state database and names the default cache directory and tmux
socket, so existing and future worktrees in different repositories cannot
reap or rearrange one another.

TOML tables merge by key. Scalar values and arrays replace the user value completely, so a repository's `[[actions]]` or `[[automations]]` list is authoritative when present. `$WT_CONFIG` selects a different user config; it does not disable repository overrides. Each process resolves this merged configuration once at startup. A config warning (a reserved action key, for example) is logged and sent to the attention feed once, not at every start: `<cache root>/config-warnings-<hash of the repository id>.json` records the warnings already reported for that repository, and one that goes away and comes back is reported again. `wt doctor` always lists the standing ones. A key no section reads loads as if it were absent and is reported as a config warning, with the nearest key that is read when it is a likely misspelling: `[maintenance] state_record is not a setting; did you mean state_records?`. wt carries the selected repository file into child processes with `$WT_REPO_CONFIG`, which also provides an explicit repository-config path for scripts that cannot preserve the invocation directory.

For example, shared personal defaults can live in `~/.config/wt/config.toml`:

```toml
[branch]
prefix = "yourname"

[ui]
activity_pane = "full_width"
```

Each repository can then provide the required paths and any project-specific settings in `.wt.toml`:

```toml
[paths]
main_clone    = "~/Code/project-a"
worktree_root = "~/Code/project-a-wt"

[branch]
base = "develop"
```

The repository file may be committed when its values are useful to every contributor, or ignored when it contains machine-specific paths.

The loader is fail-fast: it validates the merged result at startup and exits with **one aggregated error message** listing every missing or malformed field. Neither file is required on its own: required fields may come from either layer. With no `.wt.toml` from the current directory upward and no user config, the error says to run `wt init --prefix <your-branch-namespace>` inside the repository; when `[paths]` is missing and no `.wt.toml` was found, the error names both candidate homes: run `wt init` inside the repository, or keep `[paths]` in the user config as the fallback. There is no hot reload; edits require restarting `wt`.

Only three fields are required in the merged result. Everything else has a generic default or is an optional integration that turns on when its section is present.

```toml
[paths]
main_clone    = "~/Code/your-repo"
worktree_root = "~/Code/your-repo-wt"

[branch]
prefix = "yourname"
```

The native configuration API lives in [`crates/wt-config`](../crates/wt-config/).
It resolves and validates the user config and repository `.wt.toml` once when
the process starts. Malformed values produce validation errors instead of
silently falling back to a default.

## `[instance]`

| key | required | default | meaning |
|---|---|---|---|
| `role` | no | `"controller"` | `controller` owns the TUI/layout. `worker` accepts SSH execution and agent-status commands but disables the TUI and `wt section`. |

Use the same wt installation on both machines. A remote execution host opts
into worker mode in its user config:

```toml
[instance]
role = "worker"
```

The controller verifies this role, the worker protocol version, and the
running build during its SSH handshake. Protocol compatibility controls
whether commands may run; a differing build remains usable but is shown as a
version warning so development snapshots can be synchronized deliberately.

## `[paths]`

| key | required | default | meaning |
|---|---|---|---|
| `main_clone` | **yes** | — | The primary clone of the repo the worktrees belong to. |
| `worktree_root` | **yes** | — | Directory where worktrees are created (`<worktree_root>/<slug>`). |
| `log_dir` | no | `<cache root>/logs` | Per-worktree destroy logs live here; daily structured app logs go to the derived `<log_dir>/app` subdirectory. |
| `lock_dir` | no | `<cache root>/locks` | Per-slug operation locks (what drives the "setting up…" busy state). Also holds the limits shared by every wt process that uses this directory, each a set of numbered lock files: `__process-heavy-<n>.lock` (heavy commands such as `git worktree add` and remove, Rift create and remove, the destroy hook), `__fleet-scan-<n>.lock` (reads of every checkout's Git status), `__dependency-install-<n>.lock` (3 dependency installs at a time, the main clone's included) and `__quarantine-delete-<n>.lock` (2 deletions of removed checkouts at a time). The heavy and fleet-scan counts follow the core count (2 to 4 and 1 to 4). Action runs lock here too: `action-<hash>.lock` (serializes starting, killing and reconciling one worktree's actions), `action-worker-<hash>.lock` (held by that worktree's running action worker), and `action-state-00.lock` to `action-state-3f.lock`, 64 shared names for run state. |
| `cache_db` | no | repository with a `.wt.toml`: `~/.cache/wt/<repo-id>/cache.sqlite`; otherwise `~/.cache/wt/cache.sqlite` | Cache-root path setting. The native app uses its parent as the **cache root** for rebuildable/runtime files: session registries, automation delivery files, manager reports, logs, locks, generated `tmux.conf`, message sockets, shims, and the per-source query cache under `query/` (last known board data shown at launch; deleted and rebuilt whenever the repository, the configuration or the cache schema changes, and for a development build whenever the build changes). Durable section and status state lives in the SQLite state database, not this cache root. |
| `state_db` | no | repository with a `.wt.toml`: `~/.local/state/wt/wt.sqlite`; user-config-only compatibility mode: `<cache root>/wt.sqlite` | Authoritative SQLite state shared by local repositories and partitioned by `repo_id`. Normally leave this unset. The canonical repository path stored with each id is a collision guard. |
| `wt_source` | no | absent | Optional wt source checkout for the `,` developer session and `<` palette. Supports `~`. Native installs do not require a checkout. When it is unset or the directory is missing, the footer still shows `[,]`, `,` answers that the wt source session is unavailable and names this key, and the `<` palette opens with every entry greyed and the reason beside it (`paths.wt_source not set`, `wt source checkout missing`). |
| `dotfiles` | no | `~/.dotfiles` | Repo behind the general-purpose config session (`.` and its `>` palette). While the directory exists the footer always shows `[.]`; when it does not, the footer shows no `[.]`, `.` answers `dotfiles session is unavailable: configured path <path> does not exist` and starts nothing, and the `>` palette opens with every entry greyed (`dotfiles checkout missing`). |

### Repository identity is a property of the repository, not of your shell

Every default above keys on `<repo-id>`, and that id comes from the repository
the command acts on — `paths.main_clone`, or the directory of a `.wt.toml`
outside `worktree_root`. It deliberately does **not** come from whichever
`.wt.toml` happens to be nearest the working directory. A worktree carries a
copy of its repository's `.wt.toml` (the backends clone the whole tree) and a
shell outside the repository finds none at all, so a cwd-derived id gives one
repository several namespaces: several state databases, several cache roots and
several tmux servers, each internally consistent and blind to the others. A
status asserted in a worktree is then invisible everywhere else, `wt manager
send` cold-starts a manager on a tmux server the TUI never reads, and a tracker
id set in the TUI is invisible to the session it names.

`wt` inside a linked worktree and in the main clone resolve the same repository
configuration. From an unrelated directory, set `$WT_REPO_CONFIG` or supply
`paths.main_clone` and `paths.worktree_root` in the user config.

### Running a second isolated instance

Repository `.wt.toml` files are isolated automatically: their path-derived id partitions durable database rows and derives distinct cache roots and tmux sockets. Explicit overrides remain useful for test/dogfood instances:

```toml
[paths]
main_clone    = "~/Code/other-repo"
worktree_root = "~/Code/other-repo-wt"
cache_db      = "~/.cache/wt-other/cache.sqlite"

[tmux]
socket = "wt-other"
```

Pick it with `WT_CONFIG=/path/to/config.toml` (or let a repo `.wt.toml` supply the same keys). `WT_TMUX_SOCKET` still overrides `[tmux] socket` and still propagates into every session the tmux server spawns — that precedence is deliberate, since a `wt` call made *inside* an already-running session must resolve the socket it was started under regardless of what config it later reads. Putting the socket in config is what removes the need to wrap every entry point in a shell function that exports the variable.

## `[tmux]`

| key | required | default | meaning |
|---|---|---|---|
| `socket` | no | repository with a `.wt.toml`: `"wt-<repo-id>"`; otherwise `"wt"` | Socket name (`tmux -L <socket>`) for the wt-private tmux server that hosts every agent, shell, diff, dev-server and action session. `WT_TMUX_SOCKET` wins when set. |
| `terminal_config` | no | built-in terminal preamble | Literal tmux configuration replacing the entire terminal preamble, including mouse, clipboard, hyperlinks, terminal features, extended keys, alternate-screen, status and title settings. Omit to follow wt defaults; set to a TOML multiline literal string to pin or customize every terminal setting. An empty string deliberately removes the preamble. wt still appends the observed terminal palette and F10/F11/F12 bindings that detach to the wt board. Applies when the server starts or an interactive attach reloads its config; terminal capability changes can require detaching and reattaching. |

## Codex terminal settings

wt does not pass Codex CLI configuration or feature overrides when launching
or resuming a session. Set TUI preferences in Codex's own `~/.codex/config.toml`,
for example `[tui] alternate_screen = "auto"` and `animations = true`.

## `[branch]`

| key | required | default | meaning |
|---|---|---|---|
| `prefix` | **yes** | — | Branches you create become `<prefix>/<id>-<slug>`. |
| `base` | no | `"main"` | Trunk branch name. Diff bases, sync counts, merge detection all resolve against `origin/<base>`. |
| `id_pattern` | no | `"^[a-z]+-(\\d+)(?:-|$)"` | Regex (no flags) matching an issue ID at the start of a slug. The default matches Linear/Jira/Shortcut-style ids (`eng-1234`, `inf-99`). |
| `slug_max_len` | no | `50` | Slugs generated from issue titles are truncated to this length. |
| `keep_fresh` | no | `[]` | Extra local branches the **main clone** keeps current, alongside `base`. See below. |
| `babysit_ready` | no | `[]` | Risk levels (`low`, `medium`, `high`) at which a worktree's own agent merges its `ready` instead of leaving it for the human. When that agent asserts an ungated `ready` at a listed risk, `wt status` tells it the merge is its own and to use the `babysit` skill; a `--blocked-on` gate, a status another session or a person set, and a branch already babysat print nothing. Empty means the human merges ([fleet.md](fleet.md#agency-levels)). |
| `production` | no | *(none)* | Optional promotion branch for the list's release-position glyph. Must equal `base` or appear in `keep_fresh`. A merged PR's exact merge commit must be reachable from this branch before wt marks it “in production”; this means branch promotion, not verified deployment. |

### `keep_fresh` — reference branches nobody forks from

```toml
[branch]
base       = "staging"
keep_fresh = ["main"]
production = "main"
```

When you fork from `staging`, `main` is still the branch you check
against to see what is in production — and nothing was keeping it
current. `git fetch --prune` (which wt's origin fetch runs every few
minutes) moves every `origin/<branch>`, but only the local head named by
`base` was being advanced, so `git log main` in the main clone answered
about the last time somebody typed `git fetch origin main:main` by hand.

Each named branch is advanced in the main clone on every fetch:

- Not checked out → `git branch --force <branch> origin/<branch>`, which
  also **creates** it when the clone never had it. A `keep_fresh` entry
  is a request for a local head that tracks origin, so absent is the
  condition it exists to fix. (`base` keeps its historical
  skip-if-absent behaviour — it is a branch wt assumes the clone already
  manages.) `branch --force` rather than a raw ref write because it
  refuses to move a branch checked out in another worktree.
- Checked out and clean → `git merge --ff-only`.
- Checked out and dirty → skipped. `origin/<branch>` is fresh either
  way, and that is what the semantic checks read.

**Fast-forward only, in every branch of it.** A local head that has
diverged is left exactly where it is, with one warning on the attention feed
until the condition clears. A main clone with local changes stays behind the
same way, and says so.
This runs unattended; the one thing it must never do is pick a winner.

Only the main clone is touched. Under the `rift` backend each worktree
is an independent clone with its own refs — see
[backends.md](backends.md#stale-remote-tracking-refs).

## `[environments.staging]` and `[environments.production]`: optional deploy probes

A branch landing is not a deploy. Without a probe, wt takes a stage to be
running whatever its branch holds: staging runs `[branch] base`, production
runs `[branch] production`. A probe tells wt what the stage is actually
running, so a post-merge check waits for the deploy instead of guessing a
delay.

```toml
[environments.staging]
deployed = ["curl", "-fsS", "https://staging.example.com/version"]

[environments.production]
deployed = ["./scripts/deployed-sha", "production"]
every_seconds = 120
```

| key | required | default | meaning |
|---|---|---|---|
| `deployed` | **yes** | — | Argv, run in the main clone with no shell. It exits 0 and prints the deployed commit SHA: the first whitespace-delimited token of stdout, 7 to 40 hexadecimal characters. The first element is the program and cannot contain a `{{...}}` template. Prefer the full 40-character id (see below). |
| `every_seconds` | no | `60` | How often the probe runs. Minimum `15`. |
| `timeout_seconds` | no | `20` | A probe still running after this long is stopped and counts as a failure. |

Only `staging` and `production` exist, the two stages a
[`--verify-in-*` check](cli.md#the-check-that-can-only-run-once-it-ships) can
name; any other table is a load error. Each stage is independent: configure
one, both or neither.

After each successful probe wt points `refs/wt/deployed/<stage>` in the main
clone at the reported commit. When the clone does not have a commit reported
by its full 40-character id, wt fetches that one object from origin; if
origin answers that it does not have it, wt does not ask again until the
probe reports another commit, while a fetch that failed (origin unreachable)
is retried on the next probe. An abbreviated SHA the clone does not have yet
is not fetched for: the probe reports it as not known locally yet and it
resolves once wt's regular origin fetch has brought the commit in. A landing **is deployed to a stage** when its commit
(HEAD, or the exact merge commit of the PR merged at HEAD) is that commit or
an ancestor of it. The board, [`status.verification_due`](automations.md#triggers)
and [`stage.deployed`](automations.md#triggers) all read that one ref, so
they cannot disagree. `git rev-parse refs/wt/deployed/staging` shows what wt
last saw.

With a probe configured for a check's stage:

- the check comes due once the landing is in Git **and** deployed there;
  until then the row reads `awaiting staging deploy` or
  `awaiting production deploy` and asks nothing of anyone;
- a stage whose probe has not answered yet is not deployed, so checks wait;
- cleanup retention is unchanged: the worktree is kept from the merge on;
- `status.verification_overdue` still counts from the Git landing, so a
  probe that stopped answering cannot hide a check owed for days.

A failing probe keeps the last recorded commit. A failure that outlasts
three intervals is reported in the attention feed, once per distinct error
(a non-zero exit, output that is not a SHA, a commit that is neither in the
clone nor on origin). While it is reported, every
[watch](cli.md#wt-wake-condition--m-prompt---before-release---slug-slug)
still waiting for a deploy to that stage records it as its problem, which
`wt watch` shows. A watch's `+<duration>` after a stage counts from the
first pass that saw the stage's recorded commit contain the change, so a
deploy the probe could not see starts no clock. The probe runs on each host
that loads this configuration, with that host's credentials.

## `[[checks]]`: probes a watch can wait on

A [watch](cli.md#wt-wake-condition--m-prompt---before-release---slug-slug) can wait on anything a
command can answer: a secret being set, a feature flag, a migration having
run. Each `[[checks]]` entry names such a command; a watch refers to it as
`check:<id>` or `check:<id>=<arg>`.

```toml
[[checks]]
id = "secret"
description = "a secret is present in the production vault"
run = ["./scripts/has-secret", "production", "{{arg}}"]
every_seconds = 300
```

```sh
wt status ready --risk low --blocked-on "needs STRIPE_KEY in production" --until check:secret=STRIPE_KEY
```

| key | required | default | meaning |
|---|---|---|---|
| `id` | **yes** | — | The name in `check:<id>`. Letters, digits, `-`, `_` and `.`; unique. |
| `description` | no | *(none)* | What the check answers, shown by `wt watch check`. |
| `run` | **yes** | — | Argv, run in the main clone with no shell. Exit `0` means it holds, `1` means not yet; any other exit, or a timeout, is an error that `wt watch` shows while the watch keeps waiting. The first element is the program and cannot contain a `{{...}}` template: a load error. |
| `every_seconds` | no | `300` | How often it runs while a pending watch needs it. Minimum `30`. |
| `timeout_seconds` | no | `30` | A run still going after this long is stopped and counts as an error. |

`{{arg}}` (the text after `=`, empty without one), `{{slug}}` and `{{branch}}`
(the worktree the watch belongs to) and `{{main_clone}}` are replaced inside
each argument. A value never splits into further arguments and is never read
by a shell, so an argument written by an agent cannot run anything the
command itself does not. For the same reason `check:<id>=<arg>` is refused
when it is set if the argument starts with `-` (the command would read it
as one of its options) or contains a control character. A check runs only while a pending watch waits on
it, at most two at a time, on each host that evaluates that watch, with that
host's credentials. A watch naming an id that is not configured is refused
when it is set.

## `[notify]`: an extra notification command

`wt notify` and other watch notifications raise a desktop banner on the host
whose TUI evaluates them. `[notify] command` sends the same title and body
somewhere else as well, for a banner nobody is at the desk to see.

```toml
[notify]
command = ["./scripts/push-to-phone", "{{title}}", "{{body}}"]
```

| key | required | default | meaning |
|---|---|---|---|
| `command` | no | *(none)* | Argv run for each watch notification, beside the banner. |

`command` is argv, run in the main clone with no shell, with `{{title}}`
(`wt · <slug>`) and `{{body}}` replaced inside each argument. A non-zero exit
is reported; the notification counts as delivered when either the banner or
the command succeeded, and is tried again later when neither did. It applies
to watches only: `builtin:notify` rules keep raising the banner alone. The
one exception is the notice that timed watches came due while no engine judged
them (titled `wt · missed wake-ups`), which goes to the attention
feed and to this command, once per gap.

## `[history]`: which skill uses a worktree's history records

A worktree's history can show when a skill or slash command was used in its
session, such as `/fable-review`. Nothing is recorded until the skills are
named here.

```toml
[history]
skills = ["fable-review", "check"]
stamps = ["fable-review"]
```

| Key | Required | Default | Meaning |
|---|---|---|---|
| `skills` | no | `[]` | Skill or slash-command names to record, without the leading slash (one is accepted and dropped). `"*"` records every one. Names match exactly and are case sensitive; a plugin's `plugin:name` matches an entry that is the whole `plugin:name` or just `name`. An entry that is empty or contains whitespace fails the load. |
| `stamps` | no | `[]` | Skills whose round leaves a review stamp on the worktree, named as in `skills` (no `"*"`; letters, digits, `_`, `:`, `.`, `-`). A stamping skill is recorded in history whether or not `skills` lists it. |

A stamp marks a worktree that has been through a round of the skill. The
skill starting leaves it pending; the first `wt status <state>` after it
whose state is not `working` or `review` earns it, at the HEAD of that
assertion, so a round that is interrupted never stamps. A stamped row's
status marker is a star, solid while HEAD is the stamped commit and hollow
once it has moved (`✦` and `✧` in CLI output). The stamp stays when the head moves or the status is asserted
again; a new round replaces it, and `wt status --clear` and `wt next` remove it.
[`wt mark --stamp <name>`](cli.md#wt-mark-text---slug-slug--wt-mark---claude-hook)
stamps by hand.

wt learns of a use from the session's harness through
[`wt mark --claude-hook`](cli.md#wt-mark-text---slug-slug--wt-mark---claude-hook),
a Claude Code hook you add yourself; no other harness reports skill uses.
Builds older than the one that added this table ignore it and skip the
events it records.

## `[[remotes]]` — optional SSH worktree hosts

Configure one or more machines whose clone, config, and worktree root remain
authoritative for execution. Set `[instance] role =
"worker"` on that machine. The controller TUI polls the worker's worktree
summaries and renders them in the same sections as local worktrees, with a
small remote indicator on each row. `Ctrl+N` forwards the normal `wt new`
lifecycle over SSH; F10/F11/F12 on one of those rows attach to that
worktree's remote tmux shell, diff, or AI session. The `!` picker is identical
for local and remote rows: requirements/templates use one normalized row model,
while tracked commands, custom prompts, dev controls/logs, and cancellation run
against the selected checkout through SSH. `n` creates on this machine
until `Tab` in its prompt picks another host, which `n` then remembers; `N`
creates beside the selected branch on that row's host.

The controller checks the worker platform, protocol, and build identity before
forwarding commands. It provisions an immutable, checksum-verified native
runtime matching the controller build, then binds commands to that executable.
Same-platform hosts can use the verified running binary; cross-platform hosts
need the exact published native artifact. Source files and project dependencies
are not uploaded. Each worker process resolves one configuration of its own.

The last successful remote inventory is persisted with the rest of wt's query
cache (`<cache root>/query/host-<id>.json`). At launch those rows appear at once
with the list marked `cached`; if the host sleeps or becomes unreachable, they
remain visible as last-known state and are marked `host unavailable`. They are
never interpreted as deleted worktrees and never authorize an action on that
host. The inventory carries agent work-status assertions and the
worker's full dev-server health snapshot, so the controller renders the same
status dot, live bolt, URL, startup/restart/queue state, and crash diagnostics
as it does for local rows.

The controller fetches this through the versioned hidden `_snapshot` contract,
not by treating the human-facing `wt ls --json` schema as an RPC. Local and
remote adapters therefore produce the same nested application state; SSH
location changes execution routing and adds the server glyph, not feature or
badge behavior.

Section assignment, ordering and fold state all belong to the
controller. A worker-reported section is ignored; a newly discovered remote row
starts in the controller's Inbox. Moving it records a host-qualified (`host` +
`slug`) layout entry in the controller's SQLite state and never mutates the
worker checkout or database.
Filesystem, Git, tmux, and destructive operations continue to execute remotely.
Use repeated `[[remotes]]` tables to configure multiple hosts.
Each SSH host may be configured once; remote row identity includes the host
and selected worker config, so same-named worktrees on different hosts remain
distinct even when their display labels match.

```toml
[[remotes]]
host = "cachy"                 # SSH host or ~/.ssh/config alias
label = "cachy"                # optional; defaults to host
wt_path = "~/.wt/bin/wt"       # optional

[[remotes]]
host = "linux-worker"
config = "~/.config/wt/project.toml" # optional worker config selector
```

| key | required | default | meaning |
|---|---|---|---|
| `host` | **yes** | — | SSH destination or alias used by `ssh`. |
| `label` | no | `host` | Short name in the prompt and event log. |
| `wt_path` | no | `~/.wt/bin/wt` | Configured remote executable. The `~/` prefix expands in the remote account. Controller commands use the separately prepared build-matched native runtime. |
| `config` | no | worker's default config | Worker config selected for this connection. Must be an absolute path or start with `~/`; tilde expansion happens on the worker. |
| `managed` | no | `false` | The controller provisions this worker: config, clone, git and GitHub credentials, Codex settings, and `[managed.env]` secrets. Cannot be combined with `config` or `wt_path`. See [managed remotes](remote.md#managed-remotes). |
| `resources` | no | the controller's `[resources]` | Managed remotes only: a `[remotes.resources.linux]` table overriding the controller's [resource limits](#resourceslinux--optional-cpu-and-memory-limits) for this worker, key by key. A load error on an unmanaged remote, whose own config sets its limits. |

A managed remote needs no worker config, clone, or wt install. The controller
derives its directory, `~/.local/share/wt/managed/<repo-id>/`, from this
repository's identity and rewrites it on each connection. Sign-ins the worker
still needs are requested in the TUI when a request first needs them.
Managed workers use `git-worktree` storage even when the controller uses Rift,
so the worker does not require a separate Rift installation.

```toml
[[remotes]]
host = "beast"
label = "Beast"
managed = true
```

## `[managed]` — settings for every managed remote

| key | required | default | meaning |
|---|---|---|---|
| `env` | no | `{}` | Map of uppercase variable name to a shell command run on the controller (in the main clone, 30-second limit). Its output, minus one trailing newline, becomes that variable on every managed worker, in wt commands and agent sessions. A failing command leaves the variable unset and shows a warning. |
| `services` | no | `{}` | Named executable argv arrays served on the controller by `wt controller serve`. Callers select a name and send JSON stdin; they cannot change the program, arguments, working directory, or environment. |
| `files` | no | `{}` | Map of worker-relative destination to a controller source file. Files are mirrored beneath `$WT_MANAGED_FILES` (`$WT_MANAGED_ROOT/files`) on each connection. Sources beginning with `~/` use the controller home; relative sources use the main clone. |

```toml
[managed.env]
CLOUDFLARE_API_TOKEN = "op read op://Dev/Cloudflare/token"

[managed.files]
"scripts/cleanup.py" = "~/.dotfiles/scripts/cleanup.py"

[managed.services]
tracker = ["/absolute/path/to/tracker-bridge", "serve-request"]
```

Service names use ASCII letters, digits, hyphens, or underscores; the `__wt_`
prefix is reserved. Arguments are literal, without shell or `~` expansion.
The service runs in `paths.main_clone`, with controller credentials, and with
`WT_CONTROLLER_BRIDGE`, `WT_CONTROLLER_SOCKET`, `WT_MANAGED_ROOT`, and
`WT_MANAGED_FILES` removed to prevent proxy loops.
Run the controller daemon independently of the TUI, under the host service
manager. Restart it after changing service definitions. `wt controller status`
checks its loaded configuration and native build against the current selection. The daemon
supervises SSH forwards to managed hosts; those hosts receive a private Unix
socket address in `WT_CONTROLLER_SOCKET`. The controller must be reachable.

Requests have a 2 MiB JSON input limit, a 2 MiB limit per output stream, a
120-second subprocess deadline, and four concurrent slots. Busy requests are
rejected before execution. A lost reply is an uncertain outcome, never an
instruction to replay a mutation. Shutdown stops admission and drains accepted
requests under their existing deadlines.

Hooks can use `"${WT_MANAGED_FILES:-$HOME/.dotfiles}/scripts/cleanup.py"`
to share the same command locally and on managed workers. Destinations must
be relative without `.` or `..` components; internal tree manifest names are
reserved. Declared sources must be readable regular files. Missing sources
fail provisioning before any worker update is sent. Executable files stay
executable; worker copies are private (0700 or 0600). Limits are 64 MiB per
file and 128 MiB total. Contents are copied byte for byte; missing, modified,
or incorrectly permissioned copies are repaired on the next connection.
Removing a declaration removes its previously
provisioned copy on the next connection. Commands are never scanned for
undeclared dependencies.

wt owns `PATH`, `HOME`, `WT_CONFIG`, `WT_REPO_CONFIG`, `WT_MANAGED_ROOT`,
`WT_MANAGED_FILES`, `WT_SESSION_ENV`, `WT_SESSION_SOURCE`, `CODEX_HOME`, `GH_CONFIG_DIR`, `GIT_CONFIG_GLOBAL`, and
`GIT_TERMINAL_PROMPT` on managed workers; these names are rejected.

An unmanaged remote machine needs its own `~/.config/wt/config.toml`, including
`[instance] role = "worker"`; do not point the local process at a mounted
remote filesystem. `wt remote agent start <slug>` first runs a non-interactive
remote `wt skills sync --yes`, provisioning missing/current bundled skills and
the managed instructions block before any harness command is typed. Personal
or modified copies keep the normal skills-sync protection and are not
overwritten. The worker then fails closed if the selected harness still cannot
resolve `start`. Every spawned harness also receives the selected runtime
launcher's directory at the front of `PATH`, so the skill can call
`wt status` even when that directory is absent from the SSH login PATH.

`wt remote [args…]` remains a
diagnostic/admin escape hatch, but normal work happens from the unified local
Inbox.

## `[lifecycle]`

| key | required | default | meaning |
|---|---|---|---|
| `env_files_to_copy` | no | `[".env"]` | Files copied from the main clone into each new worktree during setup. |
| `copy_globs` | no | `[]` | Glob patterns resolved relative to the main clone and copied into each new worktree with their paths preserved. Dotfiles are included except root `.git` metadata, existing destinations are not overwritten, and patterns must be relative without `..` segments. Example: `[".agents/**"]`. |
| `install_command` | no | *(auto-detect)* | Dependency install run in a fresh `git-worktree` checkout, via `$SHELL -lc`. Unset ⇒ detect the project's package manager from its lockfile; no recognized lockfile skips the install with a note. The `rift` backend never installs — files arrive through the copy-on-write clone. This setting concerns the managed project, not wt's own runtime. |
| `seed_from_main_clone` | no | `false` | macOS, detected pnpm installs only (no `install_command`). Before a new checkout's install, clone the main clone's `node_modules` into it copy-on-write (pnpm's own entries, for the root and each workspace project; not tool caches such as `.vite` or pnpm's leftover `.old_modules-*`), then run `pnpm install` as usual, which relinks the checkout to its own paths and reconciles any difference. It helps when the checkout's lockfile equals the main clone's, the usual case for a branch fresh off the trunk the main clone follows: on a 33-project workspace, about 18 s instead of 55 s. With a different lockfile the gain is small (73 s instead of 88 s measured). It seeds only from a settled main clone (the lockfile pnpm last installed equals its lockfile), waits for wt's own main-clone install, discards the copy and installs in full when pnpm's state in the main clone changed during the copy or a copy fails, and lets pnpm empty the seed if the branch changes pnpm's layout settings. Not guarded: `pnpm install` run by hand in the main clone, with an unchanged lockfile, that is still writing packages through the whole copy. |
| `destroy_command` | no | *(none)* | Teardown run at destroy, inside the checkout, via `$SHELL -lc`, just before the process reaper and the backend remove. `{{path}}` and `{{slug}}` substitute; `{{port}}` is not substituted here (a teardown that needs the dev port belongs in [`[dev_server] stop_command`](#stop_command--because-stopping-a-process-releases-only-a-process), which runs on every removal). Never blocks the destroy: a non-zero exit or a hang past 5 minutes is logged and the removal proceeds, but it also raises an attention-level warning, because a failed *destroy* teardown never retries — the trigger was the removal that just happened, so whatever it owned is orphaned with no future sweep. |

### `destroy_command` — what it is for

The reaper's `lsof` scans get an 8s budget each (76ms on an idle box, so only a saturated machine reaches it). A blown budget is treated as **unknown**, never as "nothing is listening" — lsof buffers, so a SIGKILLed scan returns zero bytes that parse as a clean empty answer, and reading that as complete skipped the reap and leaked the port block. It retries once and then logs an attention warning naming the worktree.

The destroy-time **process** reaper kills anything holding a listening TCP socket whose cwd is inside the worktree. That covers a hand-started `pnpm preview` or a stray watch runner, and nothing else. Resources a dev server creates *outside* the process tree are invisible to it — **docker containers above all**: a container has no cwd in the worktree, and its published host ports are held by the docker daemon, so neither half of the reaper's match ever fires.

The failure that follows is indirect enough to be hard to read. A stack left running after its worktree is destroyed keeps its host ports; wt frees the slug's dev port and hands it to the next worktree (correctly — it probes, and the *dev* port really is free); that worktree derives the same downstream ports from it and dies on a `port is already allocated` error naming a container wt has never heard of.

`destroy_command` is the hook for releasing that. It is deliberately a shell command rather than anything docker-aware, because the same shape covers tunnels, sandboxes, and per-worktree cloud resources:

```toml
[lifecycle]
# Supabase stamps its project id on every container, network AND volume it
# creates. Match on THAT, not on names — see below. Containers first: a
# network with something attached refuses to go.
destroy_command = """
P=$(printf %.40s {{slug}})
docker ps -aq     --filter label=com.supabase.cli.project=$P | xargs -r docker rm -f
docker network ls -q --filter label=com.supabase.cli.project=$P | xargs -r docker network rm
docker volume ls  -q --filter label=com.supabase.cli.project=$P | xargs -r docker volume rm
"""
```

**Enumerate every resource KIND the tool creates, not just the obvious one.** A teardown that removes containers and stops there leaks networks and volumes silently, and the networks are the ones that bite: docker's predefined address pools are finite, and a historical incident saw ~24 orphaned ones exhaust them fleet-wide with `all predefined address pools have been fully subnetted` — an error naming nothing wt- or Supabase-related, so the first guess is always wrong, and nobody can start a stack until it is cleared. Historical measurement from this machine after a containers-only teardown: one stopped project with **0 containers, 1 network and 3 volumes** still present. `docker network prune -f` is the emergency clear; enumerating the kinds is the fix.

**Match on an identity the tool assigns, not on the container name, and test the pattern read-only before you run it destructively.** Two independent ways a name match goes wrong, both silent:

- **Docker's `--filter name=` is an unanchored regex**, so a bare `name={{slug}}` also matches every container whose name merely *contains* the slug — which includes every longer slug that starts with it. Slugs are routinely prefixes of each other, because worktrees derived from the same issue lead with the same id, so destroying `coz-1691` with an unanchored filter tears down the live stack of `coz-1691-domestic-bovid`. Historical measurement: unanchored `coz-1691` matched 12 containers, all of them the *other* worktree's; `_coz-1691$` matched 0.
- **Anchoring is not enough, because the name is truncated.** The Supabase CLI cuts its project id to 40 characters, so a 41-character slug's containers are named for the first 40 — and `--filter name=_{{slug}}$` then matches **nothing at all**. Historical measurement on `meetings-notifies-before-actually-joining` (41 chars): the anchored name filter matched 0 containers while 12 were running. That is the more dangerous of the two, because a teardown that quietly does nothing looks exactly like a teardown with nothing to do.

A **label** filter avoids both: `--filter label=k=v` is an equality test, not a regex, so there is no anchoring question and no prefix collision. `printf %.40s` reproduces the CLI's own truncation, and two slugs sharing their first 40 characters would collide inside Supabase anyway. `com.supabase.cli.project` is the label to use — `com.supabase.cli.workdir` carries the full untruncated path and looks like the better key, but the **database container does not have it**, so a filter on it leaves the heaviest container (and the port block) running.

Whatever you match on, confirm with a read-only `docker ps -a --filter … --format '{{.Names}}'` first, and count the result. The general rule: prefer an identity the tool stamps on what it created over a string you reconstruct, and treat any filter whose semantics are "contains" as unsafe.

Two behaviors worth knowing. It **never fails a destroy** — a broken teardown script leaving a worktree undeletable would be a worse leak than the one this fixes, so a non-zero exit is reported as a warning and removal continues, and a command still running after 5 minutes is killed. And it runs on every removal, whether or not a dev server ever ran there: the command gets only the checkout path and the slug, so it must tolerate having nothing to tear down.

`install_command` caveats: the same command is also used verbatim for the main-clone dependency sync ([backends.md](backends.md)), so it must not rewrite the committed lockfile (use a frozen/`ci` variant) — auto-detection picks frozen variants for that path on its own. The command string is echoed into logs and the activity pane, so don't embed secrets in it. And like `[[actions]]`/`[[automations]]`, it executes automatically — a `.wt.toml` is trusted config, so don't point `wt` at repository config you don't control.

## `[backend]` — optional

Selects how a new worktree is materialized on disk. Omit the whole section for the default. See [backends.md](backends.md) for the full semantics.

| key | required | default | meaning |
|---|---|---|---|
| `kind` | no | `"git-worktree"` | `"git-worktree"` uses `git worktree` (one shared object db). `"rift"` uses copy-on-write clones via the [`rift`](https://github.com/anomalyco/rift) binary; each checkout is an independent clone. |

```toml
[backend]
kind = "rift"
```

The `rift` backend needs the `rift` executable on `PATH`; wt initializes the
main clone lazily on first create. Existing checkouts of the other kind keep
working after a backend change because ownership is detected from disk (a
`.rift` marker), not stored in configuration. Under `rift`, files arrive
through the copy-on-write clone, so wt skips its install step and
`--no-install` has no effect.

## `[resources.linux]` — optional CPU and memory limits

Linux hosts can apply kernel limits to new agent terminals, shell and diff
terminals, tracked action commands, and dev-server commands. Their child
processes inherit the limits. Omit this section for no limits. macOS ignores
this Linux-only section.

```toml
[resources.linux]
group = "project"

[resources.linux.shared]
cpu_quota_percent = 600
memory_high = "10G"
memory_max = "12G"

[resources.linux.job]
cpu_quota_percent = 200
memory_max = "4G"
# Optional: prevent these jobs from using swap.
# memory_swap_max = "0"
```

`100` CPU percent is one CPU's worth of time. A shared quota of `600` gives
all jobs in the group six CPUs of time in total. A job quota of `200` gives
one terminal, action command, or dev command two CPUs of time in total,
including its children. CPU quotas throttle work; they do not terminate it.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Set `false` to disable limits inherited from user configuration. Without any limits, this section is inactive. |
| `group` | required when active | 1–64 ASCII letters, digits or underscores. Equal names share one budget for the same Unix user on the same host, even across repositories. Use the same shared values for every configuration in a group. |
| `shared.cpu_quota_percent`, `job.cpu_quota_percent` | unset | Positive integer. `100` means one CPU. Values above `100` permit several CPUs. |
| `shared.memory_high`, `job.memory_high` | unset | Memory threshold that causes reclaim and throttling. Must not exceed `memory_max`. |
| `shared.memory_max`, `job.memory_max` | unset | Hard memory limit. If reclaim cannot keep usage below it, the kernel can kill processes within the group. |
| `shared.memory_swap_max`, `job.memory_swap_max` | unset | Maximum swap use. `"0"` disables swap for the group. |

Memory values are quoted whole numbers in bytes, optionally followed by
`K`, `M`, `G`, or `T`. Suffixes use powers of 1024. Zero is valid only for
`memory_swap_max`. Linux can round memory limits up to a system page boundary.
A shared limit covers the full group; a job limit covers
one launch. These are limits, not reserved capacity.

The ordinary user/repository merge applies. Put personal defaults in
`~/.config/wt/config.toml` and repository overrides in `.wt.toml`. Each
unmanaged remote reads its own selected worker configuration, so set its
limits there. Managed remotes inherit the controller's policy and can
merge a host-specific override:

```toml
[[remotes]]
host = "small-worker"
managed = true

[remotes.resources.linux.shared]
cpu_quota_percent = 200
memory_high = "4G"
memory_max = "6G"
```

The worker needs cgroup v2, `systemctl`, `busctl`, and a running systemd user
manager with delegated CPU and memory controllers. Set up the user manager
and its lifetime through the host's normal administration tools. wt does not
use sudo or change host delegation. An unavailable controller or a limit that
the kernel did not apply prevents the job from starting; wt does not fall
back to an unlimited launch.

The helper enters a user scope inside the tmux pane before it executes the
job. It then replaces itself, preserving the terminal's process identity and
signals. The shared slice is `wtworkloads-<group>.slice`; each launch gets a
separate `wtjob-*.scope`. Generated slice files and settings live under
`/run/user/<uid>/systemd` and expire at reboot. Configuration remains the source
of the requested values.

Restart wt after changing configuration. Shared settings update on the next
limited launch and also affect existing jobs in that group. Existing terminal
processes keep their per-job limits; reconnecting does not move them. Start a
new terminal or deliberately restart its job to apply new per-job limits.

The board, SSH host service, tmux server, action recorders, and dev supervisors
remain outside the workload group.
Limits do not cover work delegated to a separate daemon, such as Docker or an
existing OpenCode service. Configure such services separately. Controller
reads also remain outside these terminal/action/dev budgets.
These limits control cooperative workloads; they are not a security boundary.

## `[dev_server]` — optional per-worktree dev server

Omit to disable. When configured, each worktree can run one supervised dev server: started/stopped from the `!` picker (pinned "dev server" group below the always-present "agent" pair `u`/`g` — `d` starts/restarts, `s` stops, `l` opens a live scrollable log overlay; pinned-builtin quick-pick letters are claimed before user `[[actions]]` keys, which fall back to auto-derivation) or `wt dev`, shown in the `dev` row and the bolt badge, opened with `s` and yanked with `y d`.

```toml
[dev_server]
command = "npm run dev -- --port {{port}} --strictPort"
# pnpm: drop the `--` — pnpm forwards it verbatim to the script, so vite
# would see `-- --port …`, read the flags as positionals, and silently
# start on its default port instead of the pinned one:
#command = "pnpm run dev --port {{port}} --strictPort"
```

| key | required | default | meaning |
|---|---|---|---|
| `command` | **yes** | — | Run via `$SHELL -lc` inside the worktree. `{{port}}` substitutes the allocated port (also exported as `$PORT`). Extra arguments from `wt dev start -- <args>` are shell-quoted and go at `{{args}}` (empty when there are none), else at the end of the command. Pin the server to it (`--port {{port}} --strictPort` for Vite) — auto-picking servers drift from the recorded port and break hardcoded HMR sockets. |
| `port_base` | no | `8100` | Start of the port range wt allocates from. |
| `port_range` | no | `100` | Range size. Each slug gets a stable port, persisted in the durable state database and freed when the worktree is removed. A reservation held by a slug with no live worktree never blocks another slug's allocation. |
| `url` | no | `"http://localhost:{{port}}/"` | URL template for the row, `s` open, and yank. |
| `max_concurrent` | no | *(uncapped)* | Most dev servers allowed to run at once across the whole fleet. A start beyond it is refused with exit `75`; `wt dev start --wait` queues instead. See below. |
| `stop_command` | no | *(none)* | Shell command run after the session dies on `wt dev stop` (and when a slot is reclaimed), and on worktree removal, where a failure refuses the removal unless `wt rm --force` is given. Removal skips it when no dev session is live and wt either never started a server there or saw the last `stop_command` succeed since one ran ([dev-servers.md](dev-servers.md)). `{{path}}`, `{{slug}}` and `{{port}}` substitute; `{{port}}` is empty when the slug has no recorded dev port. A failed plain stop exits 1 and reports the hook output; a failed reset stop also prevents `reset_command` (see below). **Prefer the project's own teardown over raw container commands.** A tool that starts a stack usually keeps state of its own about that stack, and removing its containers behind its back leaves it believing the project is still running — the next start then refuses, with an error that reads as a broken tree rather than a failed stop. See below. |
| `reset_command` | no | *(none)* | Destructive teardown run by `wt dev reset`, between the stop and the start: drop the state `stop_command` deliberately keeps (docker volumes, generated caches). **Skipped entirely when `stop_command` failed.** wt stops its supervisor first, and the stop hook may have partially removed resources before failing; the external state is unknown, not necessarily still up or untouched. Reset exits 1 and shows the stop-hook errors rather than risking state deletion. See below. |
| `health_command` | no | *(none)* | "Is this environment actually usable?" Exit 0 = yes; non-zero = no, first line of stdout is the message. Run on demand only — `wt dev status`, and polled by `wt dev start --wait`. See below. |

Semantics:

- **Survives wt restarts.** The server runs in a tmux session (`<slug>-dev`) on the wt-private server, independent of the board and the wt service.
- **Crash restart without thrash.** A supervisor loop restarts the command after an exit, backing off 2s, 4s, 8s… to a 60s ceiling; three runs in a row that fail to last **5 minutes** park it as `crashed`. That window used to be 10 seconds, which made the give-up unreachable for exactly the projects where looping costs most: a command that brings up a container stack and then fails on a migration takes far longer than ten seconds to get there, so every attempt read as a long healthy run, the counter reset every pass, and a deterministically-broken twelve-container stack restarted forever — degrading every other worktree's test runs while its row said `starting`. A fast-failing `vite` parked in six seconds; the slow-failing stack never parked at all. While it is retrying, the row and `wt dev status` say **restarting** with the attempt count and last exit rather than `starting`, and `wt dev status` prints the tail of the failure output inline once it parks. The row turns red and the logs stay readable via `wt dev logs` or by attaching to the pane. When the TUI observes that transition, the attention feed and toast show the last useful application-error line plus the `wt dev logs` command, so a startup dependency failure cannot hide behind a red row. A SIGINT/SIGTERM exit counts as an intentional stop, not a crash.
- **Start is restart.** Starting an already-running server kills and relaunches it (picking up config edits), with the extra arguments it last ran with. Asking for different ones while it is up is refused rather than replacing a server someone may be using ([cli.md](cli.md#wt-dev-startresetstopstatusqueuelogs-slug)).
- **Cleanup is automatic.** The session is killed with the worktree (`wt rm`, `wt clean`) and swept by the startup orphan reaper; the port reservation is freed with the slug's state.
- Vite note: if `vite.config` hardcodes `server.hmr.port`, remove it — HMR then follows `--port` automatically, which is what makes per-worktree instances hot-reload correctly.

### `stop_command` — because stopping a process releases only a process

`pnpm dev` is not one process any more. A typical one runs `supabase start`, which hands twelve containers to the docker daemon and returns; killing the tmux session takes vite down and leaves the stack up. Historical machine snapshot: four Supabase stacks running, one live dev session. Three of the four were survivors of dev servers already stopped, two of them nineteen hours old.

That matters beyond tidiness, because it is what `max_concurrent` would otherwise be counting. Capping dev *sessions* while the *stacks* leak governs a number with no relationship to the load — the cap would have seen 2 where the machine was carrying 4.

```toml
[dev_server]
# Containers and the network go; VOLUMES STAY. That asymmetry is the point:
# keeping the data is what makes retaking a slot fast, and a network holds no
# state, so leaving it behind is pure leak (see destroy_command above).
stop_command = """
P=$(printf %.40s {{slug}})
docker ps -aq     --filter label=com.supabase.cli.project=$P | xargs -r docker rm -f
docker network ls -q --filter label=com.supabase.cli.project=$P | xargs -r docker network rm
"""
```

Same rules as `destroy_command`, [matching traps included](#destroy_command--what-it-is-for) — do not match on the container name. It runs *after* the session is killed, so the teardown isn't racing a supervisor about to restart what it just tore down. It does **not** run on a restart: `wt dev start` on a running server relaunches the command, and tearing the stack down first would turn every restart into a full cold boot.

`destroy_command` and `stop_command` are separate keys on purpose. A destroy teardown may legitimately be heavier (dropping volumes, deleting generated trees), and running that on an ordinary `wt dev stop` would be a nasty surprise. Setting both to the same line is fine and common.

### `health_command` and `reset_command` — because a port is not readiness

`wt dev start` launches a supervised process and returns. That is the design, and it means **the exit code says "launched", never "ready"**. For a dev command that only runs Vite the distinction is invisible. For one that brings up a container stack, applies migrations and seeds data, it is the whole story: `supabase start` succeeds, the port opens, the URL works — and the migration phase can throw a minute later, in the background, in `wt dev logs`, long after wt reported success. What is left is a serviceable stack on a stale schema behind a green tick.

That cost a full day of misdirected work once. A worktree reported a passing test suite as red (6 files, 20 assertions) because every migration-dependent test was asserting against a half-migrated database; a second worktree was spun up to fix the non-problem; and the comparison run against `origin/staging` was invalid too, because it varied the code while holding the broken database fixed. The failure presents as a defect in the repo, not in the environment, so the investigation goes the wrong way from its first step.

wt cannot ask the question itself — it has no idea what a migration ledger is — so the project answers it:

```toml
[dev_server]
health_command = "scripts/dev/check-migrations.sh"
reset_command  = "docker volume ls -q --filter label=com.supabase.cli.project=$(printf %.40s {{slug}}) | xargs -r docker volume rm"
```

- **`health_command`** runs in the worktree with `$PORT` exported and the usual `{{...}}` substitution. Exit 0 is healthy; anything else is a problem and the first line of stdout (then stderr) becomes the message. It is **on demand only** — `wt dev status`, and polled by `wt dev start --wait`. Never on a poll: a `docker exec psql` against a live stack took **9 seconds** in a historical measurement on this machine, which is fine once and ruinous every fifteen seconds across four worktrees.
- **`reset_command`** is the destructive twin of `stop_command`, run by `wt dev reset` between the stop and the start. `stop_command` keeps the environment's state, which is what makes retaking a slot fast and is right nearly always; this drops it. It exists because the recovery was otherwise folklore — a raw `docker volume rm` nobody could discover from wt, with both obvious in-place repairs actively wrong (`supabase migration up` refuses once newly-arrived stamps sort before the last applied one, and `supabase db reset` wipes buckets that are provisioned at start rather than by migrations).

**Write the health check to distinguish "not yet" from "wrong", or let wt do the waiting.** A check that runs once cannot tell them apart: a migration replay in progress reads 29 of 35 applied, which is indistinguishable from a stale volume stuck at 29, and in one historical run it settled at 35 about a minute later. `wt dev start --wait` handles this by re-running the check until it passes or the budget expires, so the quiescence wait lives in wt once instead of being reinvented per agent (where it was, and where it was written down wrong). `wt dev status` is a snapshot and says so: an unhealthy answer from a server younger than five minutes is reported as possibly-unfinished startup rather than sending anyone to rebuild.

### The free half: `stale (rebased since start)`

Independent of any of the above, and needing no configuration: wt records HEAD when a dev server starts (`devStartedSha`) and flags the server when that commit is **no longer an ancestor of HEAD** — a rebase, reset or restack rewrote history underneath a running environment. That is exactly when anything the environment derived from the tree is describing a version that no longer exists.

Deliberately not "HEAD moved". Ordinary commits keep the anchor an ancestor and a hot-reloading server absorbs them; flagging those would fire constantly, and a warning that fires constantly is one people learn to scroll past. One `git merge-base --is-ancestor` costs 0.1s, which is why this rides the row's existing poll where the 9-second precise question could not.

### `max_concurrent` — the load governor

A dev server that costs a browser tab's worth of RAM needs no cap. One that costs a twelve-container database stack does: twelve worktrees running one each is 144 containers, and that is a machine you cannot type on.

```toml
[dev_server]
max_concurrent = 4
```

- **A slot is derived, never recorded.** It is held by a live `<slug>-dev` tmux session, read fresh from tmux on every check. There is no counter to release and nothing to drift: a slot frees itself when its session goes, whether that was a stop, a destroy, or a killed tmux server. **A crash is the exception and not an oversight** — see the crashed-holder bullet below, which is the whole reason this list does not say "crashed". The pane dies but `remain-on-exit` keeps the session, so the slot stays held on purpose. A session whose supervisor pane has exited reads as crashed, and `wt dev start` restarts it. If tmux can't be reached, the holders are unknown and the cap does *not* wave everything through.
- **Restart is never blocked.** The asking slug doesn't count against itself, so a full fleet can still pick up a config edit.
- **Parking hands back to wt.** When the supervisor gives up it calls `wt _dev-giveup <slug>`, which saves the pane's scrollback, runs `stop_command`, and ends the session — in that order, because each step destroys the input of the one before. The scrollback is the only copy of *why* it died, and a project guard's refusal (naming the cause and the fix) is exactly the artifact that ends an investigation in seconds; it used to be replaced by "dev server crashed while starting", which says the opposite of what happened. The teardown matters because a parked supervisor is the one case where the supervised process is gone while everything it created outside its own process tree is still up. Ending the session is what frees the slot, through the ordinary derivation rather than any new accounting. The marker deliberately stays `crashed`, so the row still reads crashed with no session and `wt dev logs` serves the saved scrollback.
- **A repeated fast failure stops early.** Two consecutive failures under 10s agreeing on both the exit code *and* the child's last output line are treated as deterministic, and the supervisor parks without spending its remaining attempts. Both signals are required: everything fails with exit 1, so the code alone would park genuine flakes on their second try. If the last line cannot be read the signature is **unknown**, never empty — an empty string would compare equal to the next unknown one and silently collapse the test back to exit-code-only.
- **A crashed server still holds its slot** until it parks and hands back (above), or until a reclaim sweep takes it. The supervisor parked, but the containers its command created outside its own process tree are still up, and those are what is being rationed. The refusal message names crashed holders specifically, since they are the cheapest slot to reclaim.
- **Reap-on-acquire.** When a start finds the fleet full, dev sessions belonging to no live worktree are killed (running their `stop_command`) and the count retaken before refusing. Scope is deliberately narrow: a dev server whose worktree still exists is somebody's, even with no agent attached.
- **It is a governor, not a mutex.** Two starts racing at the same instant can both see the last slot. That overshoot is one extra dev server; a real lock would have to be *released*, and a lock that must be released is the drifting counter this design exists to avoid.

Refusal is exit `75` (sysexits `EX_TEMPFAIL`), distinct from `1` so a looping agent can tell "try later" from "the dev server is broken". `wt dev start --wait` queues instead of refusing, and `wt dev queue <slug> --first` moves one waiter ahead of the rest when somebody with fleet context says it goes first — see [cli.md](cli.md#wt-dev-startresetstopstatusqueuelogs-slug).

## `[issue_tracker]` — optional integration

`read_command = ["tracker", "task", "read", "{id}"]` configures a headless
full-task reader for `wt issue --read` and the start skill. It is an argv array,
not a shell string: `{id}` is substituted literally in arguments, the executable
is fixed, and the command runs in the destination worktree. Omitting it preserves
an inherited reader, or leaves reading disabled when none is inherited. Set `[]`
to disable reading explicitly, including an inherited reader. The reader owns authentication,
Markdown rendering, attachment downloads, and any local artifacts. wt preserves
stdout/stderr and nonzero exit status (except reserved exit 3, mapped to 1);
a 300-second timeout exits 124 and reports
incomplete context. Ordinary issue-link lookup never starts the reader.

`status_command = ["tracker", "task", "statuses", "{ids}", "--json"]` adds
external tracker status to the issue row. Exactly one standalone `{ids}` argument
expands into unique, sorted task IDs from local and remote inventory, resolving
stored overrides before slug IDs and omitting explicitly detached issues. The
batch excludes `GH-*` notes issues and, when `prefix` is configured, IDs outside
that tracker prefix. The command runs once in the main clone, without a shell,
with a 30-second timeout.
Stdout must be only JSON of this shape:

```json
{"issues":[{"id":"ENG-1","status":"In Review","title":"Fix calendar"},{"id":"ENG-2","status":"Open"}]}
```

Return every requested ID exactly once, without unrequested IDs or fields other
than `id`, `status` and the optional `title`. `wt new <ID>` with no title words
runs the command for that one ID (15-second timeout, alongside creation) and
seeds the worktree's title from `title`; a blank or multi-line title is ignored
rather than failing the batch, and without one the title is the bare ID (see
[Worktree titles](tui.md#worktree-titles)).
Statuses are arbitrary nonempty single-line strings; wt assigns no tracker
vocabulary. Missing, duplicate or invalid responses reject the entire batch,
retaining the last good cache and showing the source error. When the command
fails for a batch of several IDs (a tracker may refuse a whole batch over one
task it cannot resolve), wt halves the batch until the IDs it cannot read
stand alone: the readable statuses are shown, and each unreadable ID is logged
as `issue status unavailable` and its row shows no status. Such an ID is left
out of later batches and read alone after 5 minutes, doubling to an hour, and
at once on a refresh, with one warning per step. A refusal counts against an ID in a
pass where the tracker answered for something else: a tracker that is down
refuses every ID the same way. After a refused batch with nothing read yet,
wt tries up to three single IDs, spread across the sorted ID set and starting
one further along each time; when none reads, the pass fails as a whole
and the tracker is read again after 60 seconds or on a refresh (one `issue
tracker unavailable` warning when that begins). When every ID on the board was refused alone and
nothing was read for three passes in a row, the IDs are charged after all:
each is retried every 5 minutes, not every pass, and this is not reported as
a tracker outage. A refusal reads the same whether the tracker is down or
does not know the ID, so on a board of three or fewer issues a real outage
is charged to those issues this way: their statuses can stay blank for up to
5 minutes after the tracker returns, and a refresh reads them at once. A run that times out or cannot start fails the pass as
a whole, like a tracker that reads nothing. A run that exits 77, or whose stderr
names an OAuth refusal such as `invalid_grant`, is a
[refused credential](automations.md#refused-credentials): the pass ends after that
one run, no issue is charged, the reader waits 5 minutes (or a refresh), and the
attention feed shows the stderr's last line once, so end it with how to sign in
again. No reader or no IDs means no subprocess. Omission inherits the reader;
`[]` disables it. `affects = ["issue"]` action completion and `r` refresh it
immediately; a three-minute poll picks up changes made outside wt.

Optional presentation maps exact status labels to icons and six-digit RGB colors:

```toml
[issue_tracker.status_styles]
"In Review" = { icon = "review", color = "#2563EB" }
"Completed" = { icon = "completed", color = "#047857" }
```

Icons are `circle`, `backlog`, `progress`, `review`, `completed`, `cancelled`,
or `blocked`. Unknown/unconfigured labels use a neutral hollow circle; the
original status text is always retained. Details show `#ENG-123 · In Review`,
or `#ENG-123 ← #456 · In Review` with an attached GitHub notes issue. The
status applies only to the tracker task. Full URLs remain the open/copy targets.

Omit the section entirely to hide the `issue` row. The section's mere presence surfaces the issue id parsed from the branch slug (`yourname/eng-1883-fix` → `ENG-1883`) as an unlinked value — useful when your tracker has no per-task URLs. Add `url_template` to turn the id into a deep link, which also powers the `i` open-issue key and the `y i` yank.

```toml
# Bare id display only — no per-task URLs exist:
[issue_tracker]

# Generic tracker with task URLs:
[issue_tracker]
url_template = "https://tracker.example.com/browse/{id}"

# Linear desktop app:
[issue_tracker]
url_template = "linear://acme/issue/{id}"
```

| key | required | default | meaning |
|---|---|---|---|
| `read_command` | no | inherited, else *(none)* | Argv that prints one task in full for `wt issue --read` and the start skill, with `{id}` in an argument (described above). `[]` disables an inherited reader. |
| `status_command` | no | inherited, else *(none)* | Argv with exactly one standalone `{ids}` argument that prints the JSON statuses described above. `[]` disables an inherited command. |
| `status_styles` | no | `{}` | Exact status label to `{ icon, color }`, as above. |
| `url_template` | no | *(unset)* | URL with an `{id}` placeholder, substituted with the uppercased issue id parsed from the slug (no API calls, no token). |
| `prefix` | no | *(unset)* | Required id prefix (lowercase, e.g. `"coz"`) for **new** worktree branches. When set, `wt new GH-970 …` (or any other prefix) fails with guidance instead of minting the branch — a GitHub issue attaches as the *secondary* id (`wt new … --gh <n>` / `wt issue <slug> --gh <n>`), never as the worktree's identity. Attaching to existing branches is exempt. |

Id parsing itself is driven by the slug shape, independent of `[branch] id_pattern`: an id (`[a-z]+-\d+`) must lead the slug or follow a `/` or `+` separator, so `eng-12-fix` and `yourname/eng-12-fix` carry `ENG-12` while a trailing word-number such as `meeting-bugs-2` is not an issue.

**Setting an id by hand:** a slug that carries no id (or the wrong one) takes an override — `wt issue <slug> --id COZ-2185`, or `#` in the TUI. Three states, not two: `--clear-id` DROPS the override (back to the slug's own id), while `--no-id` — or an empty `#` prompt — asserts the worktree has **no** tracker issue. On a slug that carries an id those are different answers, and only the second can detach it. Every reader resolves *override first, slug second*, so this is what the issue row links, what `{{issue_id}}` renders, and what `requires = ["issue.tracker"]` tests. It is deliberately an override rather than a cached parse: nothing backfills slug-derivable ids into state, because a derived value in storage goes stale the moment a branch is renamed while still looking authoritative.

**Built-in `GH-` convention:** an id with the `gh` prefix (`yourname/gh-970-fix-typo` → `GH-970`) is taken to mean a GitHub issue on this repo and links to `<origin repo>/issues/970`, bypassing `url_template`. The repo URL is derived from the main clone's `origin` remote (ssh, scp, or https forms; bare ssh-config aliases can't be resolved, so those ids render unlinked). No configuration — this works even with a bare `[issue_tracker]` section. (With `prefix` set, GH-led ids can't *create* worktrees — the supported shape there is the secondary id below.)

**Secondary GitHub issue:** independent of the slug id, a worktree can carry an attached GitHub issue number (`wt new … --gh 970`, `wt issue <slug> --gh 970` — see [cli.md](cli.md)). The issue row shows it after the primary (`#ENG-1935 ← #970`). `i` / `y i` prefer the primary tracker URL and fall back to this GitHub issue when no primary URL is available; `I` / `y I` target only the primary.

## `[harness]` — coding-agent default

The initial primary harness used by F12, agent messages, prompt actions, and
`harness = "primary"` integrations. An intentional selection made with
Shift+Tab is stored per repository and wins until changed; repositories with
no saved selection use this configured default.

Each worktree and special slot also remembers the harness last attached to or
started there (F12, the session palette, `; Tab`), in wt's state database.
F12 and the session palette use that harness on that target, live or not; the
primary decides only for a target with none recorded. A message goes to a live
session first (the remembered harness, then the primary, when several are
live), else the remembered harness, else the primary. `wt_session` pins the
`wt` slot over all of these, and a `hidden` harness is never used from memory.

```toml
[harness]
primary = "codex"
hidden = ["opencode"]
wt_session = "claude"   # optional: the wt session always runs Claude Code
# optional: the wt session's Claude uses another account's token
wt_session_claude_token_command = ["/usr/bin/security", "find-generic-password", "-s", "wt-claude-personal-oauth-token", "-w"]
# optional: extra flags for the wt session's Claude
wt_session_claude_args = ["--permission-mode", "acceptEdits"]

# optional: close a Landed row's idle agent sessions after 65 minutes
close_idle_landed_after = "65m"
# optional: restart idle Claude Code sessions onto an installed update
restart_idle_on_update = true
# optional: close idle sessions without compacting them first
compact_before_close = false
# optional: start the dotfiles session in full permissions
dotfiles_session_full_permissions = true

# optional: environment for every Claude session wt starts
[harness.claude_env]
CLAUDE_CODE_EXPERIMENTAL_CODE_MODE = "1"
```

| key | required | default | meaning |
|---|---|---|---|
| `primary` | no | `"claude"` | `"claude"`, `"codex"`, `"opencode"`, or `"pi"`. Used when this repository has no persisted override. |
| `hidden` | no | `[]` | Harnesses omitted from Tab cycling, automatic live-session routing, TUI session discovery, picker entries, and activity polling. Messaging has no harness override, so a hidden harness is not selected for a new send. The configured `primary` cannot be hidden, and at least one harness must remain visible. |
| `wt_session` | no | *(unset)* | Opt-in harness for the `wt` special session (the `paths.wt_source` checkout) only: `"claude"`, `"codex"`, `"opencode"`, or `"pi"`. When set, every path that starts, attaches to, routes to, or messages that slot (its slot key, `wt agent send wt`, slot prompt actions and automations, cold start) uses this harness regardless of `primary`, the saved Tab selection, or a live session of another harness in the slot. That other session is left running and still listed as active by `wt agent ls`, which reports the selection as `pinned`; slot prompts render with this harness's skill prefix. It cannot name a `hidden` harness, because hidden harnesses are omitted from TUI session discovery and activity polling and the wt session would never appear on the board. Unset keeps the ordinary selection. An explicit harness passed to `wt _session` still wins. |
| `wt_session_claude_token_command` | no | *(unset)* | Argv of a helper that prints the Claude account token for the `wt` special session. It selects the account, not the harness: it applies whenever wt creates a Claude process in that slot, whichever way Claude was chosen there. See [Claude account for the wt session](#claude-account-for-the-wt-session). |
| `wt_session_claude_args` | no | `[]` | Extra arguments appended, after wt's own flags, to each `claude` wt creates in the `wt` special session, such as `--permission-mode`, `--dangerously-skip-permissions`, `--model`, `--allowedTools`, or `--settings`. Each list entry is one argument, so values need no shell quoting. Like the token command it applies whenever wt creates a Claude process in that slot, and a running session keeps the arguments it started with until it is stopped and started again. Flags wt sets itself or that would make the slot non-interactive are refused: `--name`/`-n`, `--resume`/`-r`, `--session-id`, `--continue`/`-c`, `--fork-session`, `--print`/`-p`, and `--bare` (which would also ignore the selected account's token). Claude Code reads only its last `--settings`, so wt folds one passed here into the file that carries its own hooks: your keys win, and hooks add up. The contents of a `--settings` file passed here are not checked against the account selection below. A slot switched to [full permissions](tui.md#full-permissions) gets `--permission-mode bypassPermissions` after these, so it overrides a mode named here. |
| `close_idle_landed_after` | no | *(unset)* | How long an agent session of a row in the Landed block must stay idle before wt closes it, as `30m`, `2h` or `1d` (seconds `s` also work; more than zero, at most a year; anything else fails the load). Idle is what `C` closes, and the close is `C`'s, rechecked by the owning host. A session is kept while an automation for its row is pending or running, while a wake on the row comes due within this time, and while automations are paused. Unset closes nothing. Claude Code compacts a conversation idle for about 54 minutes, while its prompt cache is still warm; a time under about an hour would close the session before that, so with `compact_before_close` on wt asks a conversation worth it to compact first and closes it once that finishes, and any time works. See [Closing idle sessions](tui.md#closing-idle-sessions). |
| `compact_before_close` | no | `true` | Before an idle close (`C`, `; d` on an idle session, `close_idle_landed_after`) ends a Claude Code session, ask it to `/compact` and close it once the compaction has finished, when that is cheaper than resuming it whole: launched with wt's hooks, at least 100K tokens in context, its last reply under 50 minutes old (the prompt cache still warm), and not compacted since. Any other close is immediate, and removal, cleanup and `restart_idle_on_update` never compact. `false` closes every idle session at once. See [Compacting before a close](tui.md#compacting-before-a-close). |
| `restart_idle_on_update` | no | `false` | Restart a Claude Code session that runs an earlier build than the one installed, as Ctrl+D then F12 would: on the same conversation (`--resume`), with the account and arguments F12 starts it with, plus the permission mode and model in force in the session (a Shift+Tab switch, a `/model` choice), which the new process must report again. Only a session idle by the rule `C` closes on (no terminal attached, its turn finished with nothing pending, queued, scheduled or running in its pane, nothing typed and unsent in its prompt box) for 5 minutes without a break; on a worktree row not in the Landed block (those are left to `close_idle_landed_after`) with no automation, action, restack or removal about it; and not while automations are paused. The manager, `wt` and `dotfiles` sessions are included. A session Claude Code may still compact while idle (at least 100K tokens in context, not compacted since its last reply, which is under an hour old) waits until it has been compacted or that hour has passed, since a restarted session is never idle-compacted and its next message would re-send the whole conversation; it is checked again every 5 minutes. An unknown context size or reply time restarts as before. Left alone while it runs on the installed build: a session holding a conversation started in it with `/clear` or `/resume` (F12 would resume the slot's own), one holding permissions granted for that session alone (no flag carries them over), and one whose wt mod cannot report its prompt box, mode and model (a session started before this wt, or with mods refused; `wt doctor` counts these, and each needs one restart by hand). One session at a time, at most one a minute, each checked again under the session's locks and the checkout gate a restack or removal holds; a terminal attaching at the moment of the restart keeps it, and a message sent meanwhile waits and reaches the new process. A restart is an activity line once the new process is seen registered, idle, on the installed build and in the same mode and model; anything else after the old process was ended, wt shutting down included, is one attention line, and that session is not tried again until a later build is installed. The installed build is read from Claude Code's native installer (the `claude` on the launch `PATH` links into `versions/<version>`); with any other install, and for the other harnesses, nothing restarts. |
| `dotfiles_session_full_permissions` | no | `false` | Start the `dotfiles` special session's Claude Code and Codex sessions in [full permissions](tui.md#full-permissions), on its first start and every start after, until a person switches the slot off with `p` in its `>` palette; that choice is kept, and switching it back on returns to this default. It changes no account, token or arguments: the slot uses the ordinary Claude Code login. |
| `claude_env` | no | `{}` | Environment variables set on every interactive `claude` wt starts, in every slot including the `wt` session, such as Claude Code feature switches a shell wrapper would set for terminal sessions (wt runs `claude` directly, so shell functions and aliases never apply). Values are literal strings. Headless prompt runs (`claude -p`) do not get them. A running session keeps the environment it started with until it is stopped and started again. Refused: names that are not uppercase letters, digits and underscores; variables wt sets (`PATH`, `HOME`, `WT_AGENT`, `TMUX`, `TMUX_PANE`, `BUN_INSPECT`, `CLAUDE_ENV_FILE`); and anything that selects Claude's account or provider (`ANTHROPIC_*`, `CLAUDE_CODE_USE_*`, `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CONFIG_DIR`). |

### Claude account for the wt session

`wt_session_claude_token_command` lets the `wt` special session use a
different Claude subscription than every other session, for example a personal
subscription beside a work login. Only inference authentication differs: the
session runs the real `claude` executable with the same config directory,
settings, tools, MCP servers, skills, plugins, hooks and history as every
other session.

Each time wt creates a Claude process for the `wt` slot (`paths.wt_source`,
slug `wt`), whether from slot entry, `wt agent send wt`, a slot prompt action
or automation, or recreation of the slot, it runs the helper once. It then
exports the printed token as `CLAUDE_CODE_OAUTH_TOKEN` for that one process.
Worktree sessions, the manager, `dotfiles`, a worktree that happens to
be named `wt`, and every non-Claude harness are unaffected. Adopting or
attaching to a slot that is already running never runs the helper.

Helper contract:

- wt executes the argv directly, not through a shell. Stdin is closed, and
  stdout and stderr are captured. It inherits wt's environment without
  `CLAUDE_CODE_OAUTH_TOKEN`. It must never prompt.
- It must exit 0 within 10 seconds and print the token on stdout as one line.
  One trailing newline (LF or CRLF) is allowed. The token must be visible
  ASCII with no spaces, and output is capped at 8 KiB.
- Nonzero exit, a timeout, empty output, more than one line, other bytes, or a
  helper that cannot be run all fail the launch. wt never falls back to the
  normal login. The error names the helper and the failure, but never its
  output: stdout is the secret and stderr is discarded, because it may repeat
  the secret.

The token never appears in configuration, argv, tmux's session environment,
logs or error text. wt hands it to the new pane through a one-shot file in a
private (0700) cache directory, `auth/`, created 0600. The pane reads the
file, deletes it, and exports the token only to the `exec`ed Claude process.
If the file is missing, the pane exits without starting Claude. wt also
removes it once Claude registers or the start fails.

Claude ranks some credentials above `CLAUDE_CODE_OAUTH_TOKEN`: every
`CLAUDE_CODE_USE_*` provider switch (Bedrock, Vertex, Foundry and others),
`ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY` and `apiKeyHelper`. The selected
launch alone unsets those variables, any inherited `CLAUDE_CODE_OAUTH_TOKEN`,
and `ANTHROPIC_BASE_URL` and `ANTHROPIC_CUSTOM_HEADERS`, so a gateway
configured for the normal login never receives the selected token. If a
Claude settings file that the session reads sets `apiKeyHelper`, or sets any
of those variables in `env`, wt refuses the launch instead of letting it
replace the selected account. It checks `~/.claude/settings.json`,
`$CLAUDE_CONFIG_DIR/settings.json` (using wt's own environment), the
checkout's `.claude/settings.json` and `.claude/settings.local.json`, and
managed `managed-settings.json` and `managed-settings.d/*.json`. Settings
delivered by MDM profiles are not inspected.

wt sweeps leftover handoff files that are more than a few minutes old, which
happens only if wt or tmux died mid-launch. Like any environment variable,
the token is visible in the running Claude process's environment to processes
of the same user and is inherited by the processes Claude starts, such as
tools, hooks and MCP servers.

A Claude process keeps the account it started with. wt never restarts or
changes a live session to apply this setting. When a `wt` slot exists but
Claude never registered in it, wt replaces it as it always has, but only after
the helper has succeeded. After adding, changing or
removing it, or after replacing the stored token, stop the `wt` session and
start it again. A `wt` slot started before the setting applied keeps the normal
login; `wt agent send wt` prints a note naming the needed restart in either
direction. Tokens from `claude setup-token` can make model requests only: such
a session has no Remote Control and no claude.ai connectors, while locally
configured MCP servers work. wt does not check token expiry; an expired token
shows up as an authentication error inside Claude.

The token and its storage belong outside wt. A macOS setup can keep it in the
login Keychain:

1. Run `claude setup-token`, and approve the browser authorization as the
   account the `wt` session should use.
2. Store the printed token without putting it in argv, for example with
   `security add-generic-password -U -s wt-claude-personal-oauth-token -a "$USER" -T /usr/bin/security -w`,
   which prompts for the value. Listing `/usr/bin/security` in the item's
   access list lets the helper read it without a dialog.
3. Point the helper at it, as in the example above.
4. When the token expires (currently after one year) or is replaced, repeat
   steps 1 and 2 (a dotfiles refresh command can wrap them), then restart the
   `wt` session.

## `[guides]` — change guides

Off by default. A change guide is a short published walkthrough of one
worktree's change, written by its agent with whatever publishing tools that
agent has; wt only records where it lives. With `enabled = true`:

- `wt guide <url>` (or `wt guide <slug> <url>`) records the guide with the
  worktree's current HEAD; `wt guide` shows it, `--json` for scripts, and
  `--clear` forgets it. With guides off it records nothing and exits 2.
- The details pane's `pr` line ends with a book glyph and a `guide`
  link that opens the guide on click (also an OSC 8 hyperlink). Its color says whether it still describes the row's HEAD: green when
  recorded there, yellow when the branch moved since, dim when unknown. It is
  the first part a narrow pane shortens, to the glyph alone, then drops.
  Listing `guide` in `[ui].rows` instead gives it a row of its own that
  spells this out (`current`, `outdated: commits since`, or `none
  recorded`); without a `pr` row, that row is added automatically.
- `z` opens the guide in the browser.
- The bundled `start` and `babysit` skills ask the agent to publish a guide
  for every change its instructions do not exempt, link it at the top of the
  PR body, record it with `wt guide`, refresh both as commits land, and
  answer reader comments on it; the `manager` skill retires a recorded guide
  before removing its worktree. Which tool publishes it, where, and for which
  changes belongs in your own agent instructions.

```toml
[guides]
enabled = true
```

| key | required | default | meaning |
|---|---|---|---|
| `enabled` | no | `false` | Record, show and open change guides as described above. |

## `[github]`

| key | required | default | meaning |
|---|---|---|---|
| `reviewers` | no | `false` | Human-reviewer workflow. Set `true` when the repository uses human code review: shows the human-review badge and PR metadata, enables the `v` reviewer picker, and fires `review.changes_requested` automations. The separate `[review_bot]` track is unaffected. |
| `ignored_review_repositories` | no | `[]` | Exact GitHub `"owner/repository"` names to omit from the pinned review-request section. Matching is case-insensitive and applies to every open PR in the named repositories. |
| `ignored_checks` | no | `[]` | Glob patterns (case-insensitive, `*` wildcard only) matched against check names; matching contexts are dropped from the PR checks rollup so non-CI checks don't flip the badge. The configured `[review_bot]`'s `check_contexts` are always excluded automatically — no need to repeat them here. The one exception is a [`gate`](#review_bot--the-bot-review-track) bot's failed check that none of its open findings explains. |

## `[review_bot]` — the bot-review track

The badge/row/automation track for an automated PR reviewer. Omit the whole section for the default **CodeRabbit** preset — the exact behavior wt always had. Configure it to point the track at any other bot; the bot's own check contexts are always excluded from the CI rollup (an advisory reviewer must never flip the checks badge — it has its own badge).

Two "unresolved" models, selected by `unresolved_via`:

- `"threads"` (default, CodeRabbit-shaped): unresolved = review threads opened by `login` that aren't resolved. The newest of the bot's `check_contexts` on the head decides the rest: running is *pending*, a success with no open thread is *clean*, and any other ending (CodeRabbit's skipped, rate-limited `neutral`, failed or cancelled) is *none*, since no review happened. Open threads are an older head's findings (*stale*, and the `reviewed` wait condition does not hold) until the bot's review of the current head succeeds.
  **When the bot's check gates the merge** (`gate = true`). Some bots report one required check that fails while a finding is open and passes once the head is reviewed with none left. For such a bot, a failed check with an open thread is its review of the current head: the track reads *unresolved* and not stale, `reviewed` holds, and the failure stays out of the checks badge because the threads already report it. A failed check with no open thread is the check's own failure (the bot could not finish, its budget ran out, or the last finding was resolved and nothing ran the check again): the track reads *none*, and the check counts as failed in the checks rollup under its own name, so `pr.checks.failed` fires for it. While threads are left unread that failure reads *pending* instead, since the finding may be among them. Running, passed, skipped and neutral runs of the gate never reach the rollup.
- `"checklist"`: the bot posts a summary comment carrying a `- [ ]` task list; unresolved = unticked boxes (ticking a box in the GitHub UI is how items are accepted/dismissed). Use this when the bot posts via `github-actions[bot]` — that login is shared by every workflow, so the comment shape (`summary_marker`) is the discriminator. A bot may keep **several** live checklists at once, which is why `summary_marker` takes a list: latest-wins applies within each marker, and the counts sum across them.

```toml
# Example: an in-repo GitHub Actions "Codex review" workflow
[review_bot]
name           = "Codex"
login          = "github-actions"   # "[bot]" suffix optional
check_contexts = ["Codex code review", "Prepare Codex review", "Announce Codex review"]
unresolved_via = "checklist"
# The full pass and the per-commit delta log are independent checklists.
summary_marker = ["### 🤖 Codex review", "### 🤖 Codex follow-up reviews"]
pending_marker = "🤖 ⏳ Codex review started"
rerun_command  = "/codex-review"
```

```toml
# Example: a reviewer app whose one check is required to merge
[review_bot]
name           = "Gate"
login          = "gate-reviewer"
check_contexts = ["Gate"]
gate           = true
rerun_command  = "/gate review"
```

Note what is deliberately absent from the first example's `check_contexts`: the workflow's `Codex review complete` job, because it is a **required** check in the base branch's ruleset. Listing it would exclude a real merge gate from the checks badge, which is the opposite of the exclusion's purpose — the rule is "an advisory run must not flip the CI badge", not "anything the bot owns is invisible".

| key | required | default | meaning |
|---|---|---|---|
| `name` | no | `"CodeRabbit"` | Display name (built-in re-run action label). |
| `login` | checklist: **yes** | `"coderabbitai"` | The bot's comment/thread author login. A trailing `[bot]` is ignored when matching (GraphQL reports app logins without it). Required in checklist mode — the CodeRabbit default would silently match nothing. |
| `check_contexts` | no | threads: `["CodeRabbit"]`, checklist: `[]` | Glob patterns for the bot's check contexts / workflow job names. Drive pending-vs-done detection and are auto-excluded from the CI rollup — set them whenever the bot runs as checks/jobs so an advisory run can't flip the CI badge. |
| `unresolved_via` | no | `"threads"` | `"threads"` or `"checklist"` (see above). |
| `summary_marker` | checklist: **yes** | — | String, **or a list of strings**, identifying the bot's summary comment(s). Matched at the start of any of the comment's **first three lines** (see below). Each marker tracks its own latest comment and the unticked counts sum, so a bot posting a full pass and a rolling delta log under different headings has both counted. A comment matching more than one marker is filed under the longest. |
| `pending_marker` | no | *(unset)* | Same matching, for the bot's "review started" ack comment. An ack newer than the latest summary shows as *pending* — needed for comment-triggered re-runs, whose check runs never attach to the PR head. |
| `rerun_command` | no | *(unset)* | PR comment body that re-triggers a review. When set, a built-in "Re-run *name* review" action appears in the `!` picker (it posts the comment via `gh`). |
| `gate` | no | `false` | Threads mode only, and needs `check_contexts`: the bot's check is a required check that fails while one of its findings is open. Its failure with an open thread is a review of the current head; its failure with none is a failed check (see above). |

**Marker matching.** Both markers match at the start of any of the comment's first three lines, not strictly at the start of the body. The reason is that the conventional way to make a comment machine-identifiable is an HTML comment on its own first line, with the visible heading below it:

```markdown
<!-- codex-review-summary -->
### 🤖 Codex review
```

Under a strict prefix test, `summary_marker = "### 🤖 Codex review"` matches nothing there and the badge sits blank with no error to chase — two repos running variants of one reviewer workflow differed on exactly this. The three-line window is deliberate rather than a substring search: a human (or the bot) quoting the heading further down a long comment must not promote that comment to "the summary". Either line works as the marker; prefer the HTML comment when the workflow emits one, since it's the half that exists to be matched.

**Staleness.** A review can lag the branch head, and wt marks that state **stale**: the details row shows `(old head)` and a *clean* badge renders in the warning colour rather than green.

That colour rule is a reversal, and the reason it flipped is worth keeping. It used to leave stale-clean green, on the argument that a bot which only reviews on `opened` is stale as its *steady state*, so dimming it would make clean-green a colour you'd never see. Bots that post per-commit delta reviews broke that premise: stale became a transient again, and green-with-prose is the shape the repo rules call a false green — a contradicting fact sitting in prose beside a badge does not exist, and `(old head)` was that prose. A false yellow costs a look; a false green costs the review.

Staleness is answered three ways, in descending order of directness:

1. **The sha the bot stamps.** A per-commit reviewer names the commit it reviewed, and that is an assertion rather than an inference. wt looks for the head's 7-character prefix anywhere in a live checklist body, which covers both shapes Codex emits (a `#### \`28daaa2\`` section heading and a `<!-- codex-review-state:v1 {…,"head":"28daaa28…"} -->` trailer) without wt knowing either format. Positive-only: a bot that never mentions shas falls through to the rest unchanged.
2. **The bot's `check_contexts` on the head commit.** The checks rollup is read off the head, so a bot context there means its pipeline ran there.
3. **The timestamp proxy** — the newest summary predating the head's commit date.

The order matters because (2) lags (1) by minutes: the workflow attaches its check runs well after it posts the comment, and in that gap a review that has already come back clean reads as stale. That window is what put a yellow badge on a PR whose delta review said *No material issues found*. And (3) alone is not enough for a bot whose delta log is one comment appended to per commit: its `createdAt` is the first delta's, so it reads stale forever after.

Badge states: pending (running / re-run acked), unresolved (with count), clean, none — unresolved wins over a concurrent re-run, since old findings still need addressing. Checkbox counting skips fenced code blocks, so a suggestion block quoting checkbox syntax doesn't inflate the count. One sizing note: the summary comment is found within the PR's most recent 30 comments — on an extremely chatty PR whose last 30 comments postdate the bot's summary, the badge reads as if the bot never ran.

**Draft checks.** A draft whose checks all finished by skipping (workflows that do not run on drafts) shows its checks as passed: nothing more starts until it is marked ready, when the usual rule applies and skipped-only checks wait for the real runs.

**Drafts.** In `threads` mode the badge hides on draft PRs: clean is inferred from the bot's check context completing, and CodeRabbit's "review skipped — draft detected" run completes exactly like a real review, so a skipped draft would read green. `checklist` mode has no such hazard (clean requires a summary comment the bot actually posted, so a skip yields `none`), and those bots typically review drafts, so the badge shows there.

The badge keeps the carrot glyph for CodeRabbit and switches to a checklist glyph for any other login (deliberately not a robot — that's the Claude harness session glyph).

## `[github.events]` — optional webhook daemon

Omit for classic poll-only behavior. When present, the GitHub events listener (inside the wt service, or an open board when the service is off) accepts GitHub webhook deliveries and pushes PR/check updates to the TUI instead of waiting on the poll. Setup walkthrough: [github-events.md](github-events.md).

| key | required | default | meaning |
|---|---|---|---|
| `port` | no | `8765` | Port the daemon listens on. |
| `host` | no | `"127.0.0.1"` | Bind address. Keep loopback when the public URL terminates on this machine; set a LAN IP / `0.0.0.0` only if a separate proxy box must reach it (the HMAC secret is then the only auth boundary). |
| `secret` | no | *(unset)* | Inline HMAC secret for `X-Hub-Signature-256` verification. Prefer `secret_file`; inline wins if both are set. |
| `secret_file` | no | *(unset)* | Path to a file holding the HMAC secret (home-expanded). `wt events secret` generates one. |
| `backstop_poll_ms` | no | `600000` | github-query staleness bound while events are configured — only matters if the daemon dies or a delivery is dropped. Also how often the review list is read when no delivery reports a change to it. |

## `[diff]`

| key | required | default | meaning |
|---|---|---|---|
| `command` | no | `'revdiff --vim-motion --compact "$(git merge-base {{base}} HEAD \|\| echo {{base}})"'` | Shell command F11 launches inside the selected worktree (via `/bin/sh -lc`, so pipes and command substitution work). `{{base}}` substitutes the worktree's resolved diff base, quoted: `origin/<trunk>` normally, the parent branch for stacked worktrees. The default diffs from the merge base with that base, so commits the base gained after the branch forked do not show as reversals; a command that diffs against `{{base}}` directly shows them. Swap in `gitu`, `lazygit`, `tig status`, a `delta` pipe, or any script. Commands using `{{base}}` get their session killed when the resolved base changes (PR base flip, stack reroot) so the next F11 reopens against the right ref. |

## `[editor]`

Which editor `wt open`, the TUI's `o` / `O`, the slot palettes' `z` row, and `wt new --open` launch.

| key | required | default | meaning |
|---|---|---|---|
| `command` | no | *(unset — the built-in Zed integration)* | Shell command run via `$SHELL -lc`. `{{path}}` substitutes the checkout path, shell-quoted; a command that never mentions it gets the path appended (also quoted), so a bare `cursor` works. |

```toml
[editor]
command = "cursor {{path}}"      # or: "code -n", "idea", "zed -n {{path}}", "open -a Emacs {{path}}"
```

Leaving the section out selects **Zed**, with focus-if-already-open tracked through yabai. Setting `command` replaces that path; focus-if-open becomes the editor's responsibility. Both paths leave the terminal visible unless opted in through `ui.hide_terminal_apps`.

## `[ui]`

Terminal hiding is opt-in on macOS. For example:

```toml
[ui]
hide_terminal_apps = ["ghostty"]
```

| key | required | default | meaning |
|---|---|---|---|
| `hide_terminal_apps` | no | `[]` (disabled) | macOS application process names, matched case-insensitively, such as `ghostty`, `alacritty`, or `wezterm-gui`. Only a matching frontmost app is hidden, before opening a browser link or editor. No background terminal is hidden. This uses System Events Automation permission and is best-effort if permission is unavailable. |
| `action_groups_last` | no | `[]` | Action groups moved below the other groups in the `!` action menu, such as `["dev server"]`. Listed groups retain their item order and shortcut keys; unknown names are ignored. The custom-prompt entry remains last. |
| `rows` | no | `["branch", "issue", "dev", "pr", "claude", "git"]` | Detail-pane row order. Available ids: `branch` (renders `<branch> → <base>`; the branch gives up cells first when the line is tight, so the target is always readable), `issue`, `dev`, `pr`, `guide`, `claude`, `git`. `path` is retired and ignored, like `base` and `status` before it: the slug in the pane's border already names the checkout. `guide` shows only with `[guides] enabled`; unlisted, the guide rides the end of the `pr` line, or gets its own row when `pr` is not listed either. Unknown ids are ignored; omitted ones are hidden. The asserted work status is not a row: it renders as a fixed full-width banner at the top of the pane, so its note never truncates. A row also hides itself when its integration isn't configured (e.g. `issue` without `[issue_tracker]`, `dev` without `[dev_server]`). The rebase state (restacking / mid-rebase / conflict + files) isn't a row — it renders as a fixed block below the rows. |
| `hidden_badges` | no | `[]` | Glyph slots to suppress from the **list-pane** badge cluster. Ids: `watch` (the mark for [what the row owes](owed.md), and the bell of a row with a notification pending; the id is kept from when the slot was only the bell), `action` (running action), `dirty` (uncommitted-changes pencil), `rebase` (restacking / conflict), `deploy` (dev-server bolt), `session` (harness glyph), `review_bot`, `review` (human review), `pr` (PR state, doubling as the merge-queue slot), `checks` (CI rollup). Unknown ids fail the load. That includes `watch` on a build older than v0.1.73, which does not know the id and refuses the whole configuration, so add `"watch"` only once no session still runs an older build (sessions stay pinned to the build that started them). The rest of that release is safe to configure early: older builds ignore the `[environments]`, `[[checks]]` and `[notify]` tables and skip a rule whose trigger they do not know (`stage.deployed`, `pr.merge_dropped`) with a warning. Opt-out rather than an ordered allow-list like `rows`, because the cluster's left-to-right order is designed (`[bot] [review] [pr] [checks]` reads as one "state of this PR" run) and an allow-list would hide slots added in later versions. Details-pane segments are unaffected — hiding a badge declutters the list without losing the signal. |
| `activity_pane` | no | `"column"` | Where the activity pane (the attention and firehose feeds) sits. `"column"` puts it in the right-hand column under the details pane, so the list pane gets the full TUI height — the better default when the board is long enough to scroll. `"full_width"` spans it across the bottom under both panes with at most 12 lines of content (at least 5); extra terminal height goes to the list and details above it. The trade is the one you'd expect: `full_width` buys the feed the whole terminal width before its word-wrap kicks in (attention lines are mostly word-wrapped status notes, so width is what they spend), and pays for it in list rows. Neither changes what renders, only the box it renders in. |

Rows inside each section are always ordered by work status, and landed rows are always drawn in the derived Landed block ([tui.md](tui.md#layout)). The retired keys `sort` and `owed_sections` are ignored if an older configuration still sets them.

## `[skills]`

| key | required | default | meaning |
|---|---|---|---|
| `startup_check` | no | `true` | Check wt's bundled agent skills + managed instructions block for pending updates when the TUI starts, before the terminal is taken over (so agent sessions spawned from that run see the updates). Intact copies wt installed are updated unasked (see `auto_update`); anything else prompts y/n once. A "no" is remembered per content version and never re-asked; copies wt didn't install are never overwritten without an explicit yes. `false` disables the startup check, updates included — `wt skills` keeps working on demand. See [skills.md](skills.md). |
| `auto_update` | no | `true` | At the startup check, update an intact wt-installed copy that only trails the bundled version without asking, and note it in all activity. A first install, a locally modified copy and an unanswered template blank still ask, and a version you declined stays declined. `false` asks about every pending update, as before wt 0.2.4. |
| `claude_instructions` | no | `"auto"` | Whether `wt skills` writes the instructions block into `~/.claude/CLAUDE.md`. `"auto"` skips it when Claude Code's `agents` mod (a plugin directory in `~/.claude/settings.json` `env.CLAUDE_CODE_PLUGIN_DIRS` whose `.claude-plugin/plugin.json` is named `agents`) already loads `~/.codex/AGENTS.md`, which carries the block; `"write"` and `"skip"` override detection either way. When skipping, `wt skills sync` removes only wt's marked block from `CLAUDE.md` and deletes the file if nothing else is left. `wt skills status` prints the active mode. See [skills.md](skills.md#claude-code-and-the-agents-mod). |

## `[manager]`

| key | required | default | meaning |
|---|---|---|---|
| `wt_feedback` | no | `false` | Allows the [manager](manager.md) to send new actionable evidence to the wt owner. Does not authorize automatic papercut forwarding, progress reports or acknowledgment chains. The manager skill reads this flag at session time. |
| `organize_new` | no | `false` | Asks the [manager](manager.md#filing-new-worktrees-opt-in) to file each worktree made with the board's `n` or `Ctrl+N`: into the section its work belongs in, or a new one. One prompt per worktree, about 10 seconds after it is created and only while it is still in the Inbox; filing it yourself first drops the prompt. Worktrees made any other way (`N`, `wt new`, a handoff) are not asked about. |

## `[update]`

| key | required | default | meaning |
|---|---|---|---|
| `startup_check` | no | `true` | Check for a newer verified native release when the TUI starts and offer to install it. `false` disables the startup offer; `wt update` remains available. `WT_UPDATE=off` disables native update checks and activation for one run. See [updates.md](updates.md). |

## `[maintenance]`

| key | required | default | meaning |
|---|---|---|---|
| `enabled` | no | `true` | wt's engine (the wt service, or a board when `[service] enabled` is false) removes its leftovers once a day: installed versions nothing runs, old finished action runs, and dev-server files, inspector sockets and session logs of worktrees that are gone. `false` stops the daily pass; `wt doctor --prune` still runs it on demand. See [updates.md](updates.md#leftovers-and-the-daily-maintenance-pass). |
| `state_records` | no | `true` | Let the daily pass also drop the slug records of long-removed worktrees from the repository state (see [what it drops](updates.md#leftovers-and-the-daily-maintenance-pass)). Off, those records go only when you run `wt doctor --prune`. |

## `[service]`

| key | required | default | meaning |
|---|---|---|---|
| `enabled` | no | `true` | Boards connect to this repository's wt service, starting it when none runs, so wakes, watches, automations and the GitHub events listener run with no board open ([service.md](service.md)). `false` runs the engine inside each board, as before the service: those then run only while a board is open. `WT_SERVICE=on` or `off` decides for one run; another value is ignored with a warning. `wt service install` reads the configured value, not `WT_SERVICE`. See [cli.md](cli.md#wt-service-sub). |
| `keep_awake` | no | *(unset)* | While a watch set for a time (`wt wake 09:00`, `wt notify 3h`) is due within this long, as `30m`, `2h` or `1d` (more than zero, at most a year), the process that runs the engine (the service, or a board when `enabled` is false) holds off the machine's idle sleep, and lets go once none is: on macOS a `caffeinate -i -w <its pid>` child, on Linux `systemd-inhibit --what=idle` where it exists (else nothing, logged once), which holds off logind's idle action (`IdleAction` in `logind.conf`, off by default); a desktop environment's own suspend timer (GNOME's automatic suspend, for example) may not honour it. It prevents idle sleep only: the display may still sleep, a closed lid or a low battery still sleeps the machine, and a wake further away than the window does not keep it awake until the window opens. The child ends with the process, also on a crash, and is stopped before an in-place restart so the restarted service starts its own, never a second. A machine that slept through a wake delivers it on waking, marked late ([cli.md](cli.md#wt-wake-condition--m-prompt---before-release---slug-slug)). Unset holds nothing. |
| `keep_running` | no | `true` | The service stays up after its last board leaves, so watches, wakes and automations keep running. `false`: it exits once no board has been attached for 30 seconds and no request is in flight. A service run by a login unit (`wt service install`) keeps running whatever this says, since its manager would start it again. |

Whether boards use the service is not part of the configuration fingerprint a board compares with the service's; `keep_running` and every other setting are, so a board started after a configuration edit restarts the service.

## `[[actions]]` — the `!` menu

Pre-built actions surfaced by the `!` picker (and available as automation targets). Two kinds, distinguished by which field you set:

- **Prompt actions** (`prompt = "…"`): run the worktree's primary coding agent. Default delivery is a tracked headless run (`claude -p` / `codex exec` / `opencode run` / `pi --print`); `target = "session"` instead sends the prompt to the live F12 session, and `target = "manager"` sends it to the singleton [manager session](manager.md) prefixed `[re: B4 <slug>]` (both fire-and-forget: no completion signal, so `affects` won't auto-refresh). Claude prompts are submitted at the live session's own prompt (see [manager.md](manager.md#how-a-message-reaches-a-session)); Pi uses its native follow-up queue through the embedded extension (see [Pi sessions](pi.md)). Manager-target actions appear in **both** pickers: row-scoped in `!`, and again in the `M` [manager palette](manager.md#the-command-palette-m), where they launch against the row selected when the palette opened.
- **Shell actions** (`shell = "…"`): run `$SHELL -lc <shell>` in the worktree path; Enter launches directly with no edit step.

**Replacement semantics:** when `[[actions]]` is absent, two built-ins apply (`rebase-main` "Rebase on base", `address-review` "Address PR review"). Rebase runs headless; Address PR review sends its prompt into the existing agent session, starting it if needed. The moment you define *any* entry, your list fully replaces the defaults — to drop one default, list everything you keep.

```toml
[[actions]]
id       = "deploy"
name     = "Deploy preview"
shell    = "pnpm deploy:preview --branch {{branch}}"
group    = "deploy"        # optional picker section header
key      = "d"             # optional quick-pick letter (auto-derived when omitted)
requires = ["pr"]

[[actions]]
id         = "fix-ci"
name       = "Fix failing CI"
prompt     = "CI is failing on the PR for this branch ({{pr}}). Investigate and fix, then push."
target     = "headless"    # or "session"
affects    = ["git", "github"]
arg_prompt = "extra context"      # optional: collect a per-launch {{arg}} value
label_extract = "^Fixed: (.+)$"   # optional: regex labeling history entries from run output
```

Fields:

| key | applies to | default | meaning |
|---|---|---|---|
| `id` | both | — (required) | Unique id; what `[[automations]].run` references. |
| `name` | both | — (required) | Picker label. |
| `prompt` / `shell` | — | — | Exactly one must be set; picks the kind. |
| `target` | prompt only | `"headless"` | `"headless"`, `"session"`, or `"manager"` (see above). |
| `affects` | both | prompt: `["git", "github"]`, shell: `[]` | State domains refreshed when the run exits: `git`, `github`, `dev` (the worktree's `[dev_server]` state), `issue` (batched external tracker statuses). Explicit `[]` opts out. |
| `issue_status` | shell only | *(unset)* | Expected external status, shown immediately with `(updating)` after a tracked run launches. Requires `affects` to include `issue`. Failure/cancellation drops the expectation; success holds it, marked pending, until a tracker read that started after the run finished agrees or 30 seconds elapse. Server cache stays authoritative and is never overwritten by the expectation. |
| `requires` | both | `[]` | Preconditions; unmet entries gray out in the picker with the reason. Tags: `pr` (any PR exists), `pr.ready` (open non-draft PR), `issue.tracker` (a non-GitHub tracker ID matching the configured `prefix`, if any; settable with `#` / `wt issue --id` when the slug carries none). PR gates stay in a loading state until a live GitHub read covers the selected branch; restored board data cannot prove either presence or absence. |
| `key` | both | auto-derived | One lowercase letter or digit (`a-z`, `0-9`) in the `!` menu. Automatic assignment uses letters only; digits are explicit bindings. Uppercase and punctuation are rejected. The palettes keep some letters for their own rows. On the `!` palette: `c` (custom prompt), `j` and `k` (movement), `q` (close), `m` (merge when ready), `l` (dev log), `u` and `g` (the built-in agent actions), and `d` and `s` when `[dev_server]` is configured. A prompt action with `target = "manager"` is also listed on the `M` palette, which keeps `d t o n a s r m` as well. A reserved key, or one an earlier action already has, is a load warning that names the action, the key and what holds it (`key = "m" is not used. The `!` palette keeps m for merge when ready, so the action is listed under another letter. Choose a free key.`); the action still loads and is listed under another letter. |
| `group` | both | ungrouped | Section label; same-group actions cluster under one header. |
| `arg_prompt` | both | *(unset)* | Label for a per-launch value prompt. Picking the action first shows recent values (from `action-history.json` in the repository's cache root) plus a "new…" input; the value substitutes `{{arg}}`. |
| `label_extract` | both | *(unset)* | Regex (source string, no flags) scanned against the run's output; the last per-line match (capture group 1, or the full match) becomes the history label for the `{{arg}}` value. |
| `retry_on_failure` | shell only | `false` | When an [automation](automations.md#failure-handling-and-the-breaker) runs this action and it exits non-zero, run the fire again after 1, 5 and 30 minutes before ending it as failed. An exit of 77 says its credential was refused: the fire is held, not counted, and runs again after 5 minutes to an hour until it exits otherwise. Off by default: a failed run is reported once and never run again. Set it only on a command that is safe to run again after failing part-way. A load error on a prompt action. Runs started by hand are not retried. |
| `external` | both | `false` | This action's effect **leaves the repository** — it moves a ticket, posts a message, calls someone else's API. For a shell action that an automation runs, this is what gives the run the [post-merge treatment](automations.md#post-merge-runs-that-leave-the-repository) `builtin:close-issue` has: it does not need the checkout, so it also fires for stack members and for a retained or removed worktree. It does not change what the attention feed shows. Every tracked action run that ends, external or not, narrates there once as `Action succeeded: <slug> / <name>`, `Action failed: …`, `Action killed: …` or `Action uncertain: …` (with the error when the run recorded one), or with the label the job reported (a bulk `S` restack that kept a stack because an agent is at work records the run as skipped, not succeeded or failed, and says `Action kept: …`); only a failed automation run that `retry_on_failure` will run again is kept off it. Deliberately not implied by `affects`, which says which of *wt's own* caches to invalidate. |

**Template variables** (`{{var}}`, unknown vars pass through so typos are visible): `{{base}}` and `{{base_branch}}` both the bare name of the branch the worktree merges into (its recorded parent when stacked, else the trunk; never an `origin/` ref), `{{branch}}`, `{{slug}}`, `{{cwd}}` worktree path, `{{pr}}` PR number or empty, `{{issue_id}}` the worktree's tracker id — the `wt issue --id` / `#` override when set, else the id carried in the slug (`coz-2176-active-louse` → `COZ-2176`); empty when neither exists, empty rather than the slug, because an obviously-wrong request beats a plausible one against the wrong issue, `{{skill_prefix}}` the harness's skill-invocation prefix (`/` for Claude Code, `$` for Codex/OpenCode, `/skill:` for Pi; write `{{skill_prefix}}restack` to invoke a skill portably), and `{{arg}}` for the collected `arg_prompt` value. One var needs no subject worktree and so works in the row-less manager/slot palettes too: `{{today}}` renders the current weekday and date at dispatch time (`Tuesday, August 11, 2026`) — a long-lived session's weakest fact, since the model has a training cutoff and a compaction summary carries no timestamp. The built-in compact actions use it; an explicit var of the same name overrides it.

## `[mcp_servers]` — remote MCP servers for `mcp.event`

Named remote MCP servers (Streamable HTTP) that [`mcp.event` automations](automations.md#mcp-events) poll or stream from. Nothing else uses them.

```toml
[mcp_servers.artifacts]
url           = "https://acme.example.com/mcp"
token_command = ["security", "find-generic-password", "-s", "wt-artifacts-token", "-w"]
delivery      = "auto"
max_streams   = 10
```

| key | required | default | meaning |
|---|---|---|---|
| `url` | **yes** | — | The server's MCP endpoint. Must be `https://`; plain `http://` only for `localhost`, `127.0.0.1` or `[::1]`. |
| `token_command` | no | *(none: no `Authorization` header)* | Argv whose stdout is the bearer token. Its output is never logged, stored or included in an error, and it runs again once when the server answers 401. An exit of 77, an OAuth refusal on its stderr, or a 401 to a token fetched afresh is a [refused credential](automations.md#refused-credentials): the server's rules wait 5 minutes (or until a refresh) and the feed says so once. A 403 is an ordinary error. Store the token with `security add-generic-password -U -s wt-artifacts-token -a "$USER" -w`. |
| `delivery` | no | `"poll"` | How this server's `mcp.event` rules receive events: `"poll"` (`events/poll` on a timer), `"stream"` (one long-lived `events/stream` request; when the server does not offer push for the rule's event, wt says so on the attention feed and polls), or `"auto"` (stream when the server's `events/list` offers push for the event, else poll, quietly). Each rule streams on its own, up to `max_streams`. See [automations.md](automations.md#mcp-events). |
| `max_streams` | no | `1` | The most `events/stream` requests wt holds open to this server at once, from 1 to 50: one per rule, given to the first rules in configuration order whose event the server offers over push. The rest poll. Set it at or under the streams the server lets your account hold (a server that allows 5, and 10 for admins, takes `max_streams = 10` from an admin); a stream the server refuses at its limit polls and asks again every 10 minutes. |

## `[[automations]]` — optional, strictly opt-in

Rules that fire actions (or built-in flows) automatically off PR and stack state ([stacked-prs.md](stacked-prs.md)). No defaults ship; an absent section means nothing is automated. Deep dive on the semantics (fire keys, settle windows, circuit breaker): [automations.md](automations.md).

```toml
[[automations]]
id  = "auto-restack"
on  = "stack.parent_merged"
run = "builtin:restack"

[[automations]]
id               = "auto-fix-ci"
on               = "pr.checks.failed"
run              = "fix-ci"          # an [[actions]] id
busy             = "queue"           # or "skip"
cooldown_minutes = 30
settle_seconds   = 300
```

| key | required | default | meaning |
|---|---|---|---|
| `id` | **yes** | — | Unique rule id (used in fire-key bookkeeping and logs). `wt.watch` and `wt.check` are reserved for the rules wt runs itself (watches, and the wake for a due check) and fail the load. |
| `on` | **yes** | — | Trigger: `mcp.event` (an event from a `[mcp_servers]` entry; see [automations.md](automations.md#mcp-events)), `pr.checks.failed`, `review_bot.unresolved` (the `[review_bot]`'s findings), `review.changes_requested`, `pr.conflict`, `pr.merge_dropped` (a merge wt armed is no longer armed on a PR that is still open), `wt.merged` (a non-stacked worktree landed), `stack.parent_merged` (a stack member's parent landed), `status.working` / `status.needs_human` / `status.needs_testing` / `status.ready` / `status.verified` (the worktree's asserted work status is that state), `status.verification_due` (an owed post-merge check reached its stage; one fire per owed stage, and a rule here that prompts the worktree's own session replaces the built-in [`wt.check`](automations.md#the-built-in-check-wake) wake), `status.verification_overdue`, `branch.advanced`, `stage.deployed` (a stage's [deploy probe](#environmentsstaging-and-environmentsproduction-optional-deploy-probes) reported a new commit). A trigger this wt does not know skips the rule with a warning in the attention pane and `wt doctor` instead of rejecting the config, so an older wt (such as a session pinned to the build that started it) keeps working when a newer one adds triggers. |
| `run` | **yes** | — | An `[[actions]]` id, or a builtin: `builtin:restack` (only valid with `stack.parent_merged`), `builtin:clean` (any single-worktree trigger), `builtin:notify` (any trigger; a macOS banner), `builtin:close-issue` (only valid with `wt.merged`; closes the worktree's attached GitHub issue as completed once the branch lands), `builtin:delete-branch` (only valid with `wt.merged`; deletes the branch's ref on the origin repo once it lands, the same effect as GitHub's "Automatically delete head branches" setting for repos that have not enabled it). |
| `busy` | no | `"queue"` | When the worktree isn't quiescent at delivery time: `queue` holds the intent until it settles, `skip` drops it. |
| `cooldown_minutes` | no | *(none)* | Minimum minutes between dispatches per (rule, worktree). |
| `branch` | no | *(none)* | **`branch.advanced` only** (required there, rejected elsewhere): which branch to watch. Must be `[branch] base` or listed in `[branch] keep_fresh` — nothing else advances a local head, so watching an unfetched branch is a rule that can never fire. No default on purpose: guessing the trunk would watch the wrong thing on exactly the fleets this exists for, where the release branch is the one you *don't* fork from. |
| `stage` | no | *(none)* | **`stage.deployed` only** (required there, rejected elsewhere): `"staging"` or `"production"`. The stage must have an `[environments.<stage>]` probe: without one nothing reports a deploy, so the rule could never fire and the loader refuses it. |
| `server` | no | *(none)* | **`mcp.event` only** (required there, rejected elsewhere): the `[mcp_servers]` entry to poll. |
| `event` | no | *(none)* | **`mcp.event` only** (required there): the event type name, such as `comment.created`. |
| `arguments` | no | `{}` | **`mcp.event` only**: the subscription's arguments as a TOML table, as the server's `events/list` input schema describes them (artifacts.boo takes `artifact` and, for `artifact.answered`, `component`). Changing them starts a new subscription from now. |
| `where` | no | `{}` | **`mcp.event` only**: keep only events whose `data` has each listed field equal to the value, or to one of the list's values: `where = { kind = ["message", "thread_reply"] }`. A dotted key reaches a nested field (`"thread.id"`). An event missing the field is dropped. See [automations.md](automations.md#filtering-events). |
| `exclude` | no | `{}` | **`mcp.event` only**: drop events whose `data` has any listed field equal to the value, or to one of the list's values: `exclude = { senderId = "u_bot" }`. A missing field never excludes. Values are strings, integers or booleans, compared with the JSON value exactly (`"1"` is not `1`). A dropped event never fires; the cursor moves past it and it is counted in `wt automations` and `wt doctor`. |
| `after_days` | no | `2` | **`status.verification_overdue` only** (rejected on any other trigger): how long an outstanding post-merge verification may sit before the rule starts firing. A knob because deploy cadence is the one thing wt cannot guess — a fleet that deploys on merge wants `1`, one that batches a weekly release wants `7`, and a default wrong in either direction turns the reminder into noise or into nothing. |
| `settle_seconds` | no | `120` (merge, `branch.advanced` and `stage.deployed` triggers: `10`; `status.verification_due`: `600`, or `30` when both stages have deploy probes; `wt.created`, other status and `mcp.event` triggers: `0`) | Quiescence window: the condition must hold and the worktree be edit-free this long before delivery. Doubles as your cancellation grace period and as a delay. Status triggers default to 0 — an assertion is a deliberate write, not flappy derived state. `status.verification_due` defaults to 10 minutes because a deploy lags its merge: a run that starts once the deploy has likely finished confirms it once instead of polling for it. When both `[environments.staging]` and `[environments.production]` have a probe, the trigger itself waits for the deploy and the default drops to 30 seconds; with only one of them it stays 600. |

At runtime, `Q` lists running, queued and recent automation runs (each queued one with when it will run), `A` pauses all automations and `Ctrl+A` pauses the selected worktree (or its whole stack); both pauses persist across restarts.

`wt.created` is an opt-in single-worktree trigger with a zero-second default
settle window. It keys on the write-once timestamp of a successful `wt new`,
never retrofits existing checkouts, and respects the normal pause and dispatch
guards. This can launch a configured tracker action without making a tracker's
workflow part of wt.
