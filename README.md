<p align="center"><img src="docs/logo.png" width="150" alt="wt"></p>

<p align="center"><b>Terminal UI for keeping multiple git worktrees in flight at once.</b></p>

<p align="center"><a href="https://discord.gg/DDnxyXQgF7"><img src="https://img.shields.io/discord/1534621499665813627?label=Discord&logo=discord&logoColor=white&color=5865F2" alt="Discord"></a></p>

Each row shows live status, PR state, preview deployment, issue link, and coding-agent session activity (Claude Code, Codex, OpenCode, Pi) for one worktree, so the whole pile of in-progress work is visible on one screen. The configured coding-agent harness can also generate a title and description for each branch through its existing CLI authentication.

wt keeps what is true about the work (statuses, what each worktree still owes, gates, merge order, history, which stage a change has reached) in one durable place every harness and session can read, and leaves how an agent runs to the harness. Each worker is a full session in its own checkout that shows on the board and that you can take over, so a mistake is visible while it happens rather than after it lands. Where wt still re-implements a harness mechanic it should drop its copy once harnesses catch up; **[docs/philosophy.md](docs/philosophy.md)** says what wt is for, what it is not, and how that is reviewed.

The design principle behind all of it: **the human does only the work only a human can do** (merges, logins, judgment calls). Agents assert a per-worktree work status (`wt status`: `needs-human`, `needs-testing`, `ready` with a merge-risk level, and the rest), the list auto-sorts by what needs you, automations ping only when human action is genuinely required, and a singleton manager session coordinates the fleet. The full rationale and agency model: **[docs/fleet.md](docs/fleet.md)**.

![wt showing work statuses, sections, a stacked branch, and the attention feed in a demo repository](docs/screenshot.png)

## Requirements

Releases are published for macOS on Apple silicon. Linux is built and tested in CI but not released: build it from source (`cargo build --release --locked -p wt-app -p wt-launcher`), or open an issue to ask for Linux or Intel Mac release builds.
`git` is required for worktree operations and `tmux` is required for managed
terminal sessions. A [Nerd Font](https://www.nerdfonts.com/) is recommended for
the status and integration glyphs. No JavaScript runtime or source checkout is
needed to run an installed release.

**Optional, per integration**

- `gh` (GitHub CLI, authenticated) — the PR row and every in-TUI PR action (auto-merge, mark ready, reviewers, CI log tails).
- An editor — `wt open` and the `o`/`O` keybindings. `[editor] command` takes any launcher (`cursor {{path}}`, `code -n`, …); with the section omitted it drives `zed`, which additionally raises an already-open window rather than spawning a second one.
- [`revdiff`](https://github.com/umputun/revdiff) — what `[diff].command` defaults to, so F11 needs it installed unless you override the command. `gitu`, `lazygit`, `tig status`, a `delta` pipe or any script work equally well.
- Issue tracker — no CLI or token; the issue id is parsed from branch slugs and linked via a URL template (`[issue_tracker]`).
- Dev server — one supervised `npm run dev`-style process per worktree (`[dev_server]`): wt-owned ports, crash restarts with give-up, tmux-backed so it survives wt restarts.
- Review bot — the CodeRabbit badge/automation track, retargetable at any PR-review bot (`[review_bot]`), including checklist-style GitHub Actions reviewers.
- Coding agents: live sessions are detected from each agent's local state; starting from the TUI needs that agent's CLI on PATH (`claude`, `codex`, `opencode`, `pi`). Claude, Codex and Pi support native queued delivery. See [Pi setup and managed hosts](docs/pi.md) for the supported runtime and provider configuration.
- [`rift`](https://github.com/anomalyco/rift) — required only when `[backend] kind = "rift"`; see [docs/backends.md](docs/backends.md).

## Install

Install the verified native release with the bootstrap script:

```sh
curl -fsSL https://github.com/micthiesen/wt/releases/latest/download/install.sh -o /tmp/wt-install.sh
sh /tmp/wt-install.sh --path
```

The installer verifies the release checksum and installs under
`~/.local/share/wt`; `--path` creates `~/.local/bin/wt` when it is available.
For development builds and bounded Cargo caches, see
[development.md](docs/development.md).

`wt update` installs the latest verified release. The launcher probes
the candidate before it becomes current, and `wt rollback` restores a previously
installed build. See [docs/updates.md](docs/updates.md). `wt version` prints the
native build identity and target.

## Configure

Initialize each repository once, from anywhere inside it, then open the board:

```sh
cd ~/Code/your-repo
wt init --prefix yourname   # branches you create are named yourname/<slug>
wt
```

`wt init` writes a repository-local `.wt.toml`: the clone's path, a sibling
`~/Code/your-repo-worktrees` directory for new worktrees, the detected trunk
branch, and a path-derived namespace (`~/Code/your-repo` becomes
`code-your-repo`) that keeps each repository's state, cache and tmux sessions
apart. Once `[branch] prefix` is in your user config
(`~/.config/wt/config.toml`), a bare `wt init` reuses it. The minimal merged
configuration is:

```toml
[paths]
main_clone    = "~/Code/your-repo"
worktree_root = "~/Code/your-repo-worktrees"

[branch]
prefix = "yourname"
```

Everything else is optional and section-gated: add `[issue_tracker]`, `[review_bot]`, or `[github.events]` to turn on or retarget that integration; omit it and the related rows hide themselves (the review-bot track defaults to CodeRabbit). The loader validates everything at startup and prints every missing or malformed field at once.

For multiple repositories, put shared personal defaults in the user config and add a `.wt.toml` at each repository root. Each wt process resolves one merged configuration at startup. Repository-specific values override user defaults. Durable state lives in SQLite and is partitioned by repository identity; disposable caches and runtime files live under the repository cache root.

The full reference — every option, default, the `[[actions]]` menu, and `[[automations]]` — is in **[docs/configuration.md](docs/configuration.md)**.

## Use

`wt` with no arguments launches the TUI; press `n` to create a worktree and `?` for the full keymap and glyph legend. Each row starts with its status glyph and a two-character ID (`B4`), which every command accepts in place of the slug (`wt rm B4`). The board is a client of the repository's [wt service](docs/service.md), a background process it starts on first use that keeps wakes, watches and automations running after you quit it. Subcommands (`wt new`, `wt rm`, `wt clean`, `wt status`, `wt restack`, `wt manager`, …) run the same operations one-shot from a shell — `wt status` in particular is built for coding agents to call from inside their worktrees, and prints next-step guidance when they do.

The bottom pane defaults to a curated **attention feed** (status transitions, needs-you signals, errors); `"` toggles it with the full activity feed. `m` attaches the [manager session](docs/manager.md), the singleton fleet coordinator.

wt also distributes the agent skills and instructions that make all of that work: at startup it offers pending updates y/n (declines remembered per version), following your symlinks and rulesync/dotfiles setup to install them durably for every harness on the machine — see [docs/skills.md](docs/skills.md).

Configured SSH workers run the exact matching native build. The controller
provisions a build-matched worker runtime and keeps remote worktree state beside
local rows; commands and sessions execute on the owning host. Add
`managed = true` to a remote and the controller also provisions its config,
clone, GitHub credentials, and Codex setup, asking for a sign-in only when one
is first needed; `Tab` in the `n` prompt picks where a worktree runs. See
[`docs/remote.md`](docs/remote.md#managed-remotes).

State is push-based: filesystem watchers on git refs, worktree dirs, and wt's own state feed the UI, so it tracks commits, pushes, installs, and deploys without manual refreshing. An optional webhook listener extends that to GitHub-side events.

## Docs

| doc | contents |
|---|---|
| [docs/tui.md](docs/tui.md) | TUI tour: layout, full keymap, picker conventions |
| [docs/cli.md](docs/cli.md) | every subcommand and flag |
| [docs/configuration.md](docs/configuration.md) | complete config.toml reference |
| [docs/automations.md](docs/automations.md) | the `[[automations]]` engine: triggers, settle windows, breaker |
| [docs/philosophy.md](docs/philosophy.md) | why wt: how it decides what to take on, its boundary with the harness, what it is not, the health metric and review checklist |
| [docs/fleet.md](docs/fleet.md) | minimal human work, work statuses, and the agency levels |
| [docs/skills.md](docs/skills.md) | agent skills & instructions distribution: startup updates, rulesync/symlink awareness |
| [docs/service.md](docs/service.md) | the wt service: the background engine boards share, start at login, troubleshooting |
| [docs/updates.md](docs/updates.md) | self-updates: CI-green targeting, boot probe, crash rollback, data migrations |
| [docs/manager.md](docs/manager.md) | the manager session: the singleton fleet coordinator (`m` / `wt manager`) |
| [docs/github-events.md](docs/github-events.md) | push-based PR/CI updates via a repo webhook |
| [docs/stacked-prs.md](docs/stacked-prs.md) | stacked PRs: fork-base records, inferred stacks, `wt restack` |
| [docs/backends.md](docs/backends.md) | worktree backends: `git-worktree` (default) vs `rift` copy-on-write clones |
| [docs/architecture.md](docs/architecture.md) | internals: layers, freshness model, module conventions |
| [docs/discord.md](docs/discord.md) | Discord server wiring: #updates digest, #github feed, badge |
| [docs/installation.md](docs/installation.md) | install, updates, rollback, migrating an older install |
| [docs/remote.md](docs/remote.md) | SSH workers and managed remotes |
| [docs/dev-servers.md](docs/dev-servers.md) | `wt dev`: supervised per-worktree dev servers |
| [docs/pi.md](docs/pi.md) | Pi harness setup and managed hosts |
| [docs/development.md](docs/development.md) | contributor checks, CI and release workflows |

## Community

Questions, ideas, or a setup to show off — join the [Discord](https://discord.gg/DDnxyXQgF7).

## Logs

Application logs live under the configured log directory in
`app/wt-native.YYYY-MM-DD.log`, retaining seven daily files. The default log
directory is `~/.cache/wt/logs`. `wt logs <slug>` reads the worktree's latest
action or removal log; see [the CLI reference](docs/cli.md).
