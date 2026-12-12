# Installing native wt

The native release runs without a source checkout. wt supports macOS only, and releases are published for Apple silicon. On an Intel Mac, build from source with `cargo build --release --locked -p wt-app -p wt-launcher` in a clone of this repository. The installer says the same when a release has no build for your platform.

## Install

The bootstrap requires `curl`, `tar`, and either `sha256sum` or `shasum`. It downloads the release checksum manifest and one platform archive, verifies the archive before execution, checks that it contains only the expected release files, then starts the archive's native `wt install` command. Downloads use the `wt (+https://github.com/micthiesen/wt)` user agent.

```sh
curl -fsSL https://github.com/micthiesen/wt/releases/latest/download/install.sh | sh -s -- --path
```

The default root is `~/.local/share/wt`. The stable entry point is `~/.local/share/wt/bin/wt`, which is a small launcher selecting an immutable version under `versions/`. The `--path` option also creates `~/.local/bin/wt`; include that directory in your shell's PATH. Omit `--path` when managing the entry point yourself. Then run `wt version` to confirm the install and follow [Configure](../README.md#configure) to set up a repository.
The shell bootstrap accepts `--root ABSOLUTE_PATH` and `--release TAG`. `--release` selects one exact immutable GitHub release, including one withdrawn by marking it a prerelease, which is never offered otherwise. Without it, installation pins the native request to the exact tag used for the verified bootstrap, avoiding a race if `latest` changes during install. The native client fetches release metadata and re-verifies the selected archive before installation. A tag alone is not accepted as proof of build identity: release manifests and the archive's build information must agree with the binary's config-free identity probe.

Run `wt install --help` for options when invoking the native installer directly. `WT_INSTALL_ROOT` can set the install root for automated deployments. `WT_RELEASE_REPOSITORY=owner/name` and a loopback-only `WT_RELEASE_API_BASE` are test seams, not normal user configuration.

## Updating and recovery

Releases are installed into immutable per-build directories. The launcher and state file activate a version atomically, retaining the previous good version for rollback. Candidate apps must pass a config-free build and target probe before activation. The stable launcher is replaced only after the candidate has been staged and activated; if interrupted in that window, the previous compatible launcher can still read the install state and launch the active or fallback app.

Use `wt update --check` to see whether a newer release exists and `wt rollback` to choose a previously installed build. Failed startup confirmation can restore the retained version on a later launch. Ordinary command failures do not trigger rollback, and the launcher never replays a user's command after a candidate has started and returned an error.

## Launch agents and remote use

Scripts and launch agents should call the stable launcher at `<install-root>/bin/wt`, not a versioned executable. The stable launcher selects the active immutable app on each invocation, so updates do not require rewriting launch-agent paths. Remote installations can use the same release bootstrap with `WT_INSTALL_ROOT` and `WT_RELEASE_REPOSITORY` set explicitly; normal commands continue to run from the requested repository directory.
