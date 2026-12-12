#!/usr/bin/env python3
"""Exercise native GitHub events with an isolated config.

The listener runs inside the wt service (scripts/native-service-check.py
covers that); this check covers `wt events status` and the foreground
"wt events serve" diagnostic over loopback.
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import os
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path


def checked(command: list[str], *, env: dict[str, str], cwd: Path, ok: bool = True) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(command, cwd=cwd, env=env, text=True, capture_output=True, timeout=30)
    if ok and result.returncode != 0:
        raise RuntimeError(f"command failed ({result.returncode}): {command!r}\nstdout: {result.stdout}\nstderr: {result.stderr}")
    if not ok and result.returncode == 0:
        raise RuntimeError(f"command unexpectedly succeeded: {command!r}\nstdout: {result.stdout}")
    return result


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def request(url: str, body: bytes, event: str, secret: str, *, signature: bool = True) -> int:
    req = urllib.request.Request(url, body, method="POST", headers={"X-GitHub-Event": event})
    if signature:
        digest = hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
        req.add_header("X-Hub-Signature-256", f"sha256={digest}")
    try:
        with urllib.request.urlopen(req, timeout=3) as response:
            return response.status
    except urllib.error.HTTPError as error:
        return error.code


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True, help="built native wt executable")
    args = parser.parse_args()
    binary = args.binary.resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error(f"native binary is not executable: {binary}")

    with tempfile.TemporaryDirectory(prefix="wt-native-events-") as scratch:
        root = Path(scratch)
        home = root / "home"
        config_home = home / ".config"
        cache = root / "cache"
        repo = root / "repo"
        install_root = root / "install"
        worktrees = root / "worktrees"
        for directory in (home, config_home / "wt", cache, repo, worktrees, install_root / "bin"):
            directory.mkdir(parents=True, exist_ok=True)

        port = free_port()
        secret = "isolated-native-events-secret"
        config_path = config_home / "wt" / "config.toml"
        config_path.write_text(
            f'''[paths]\nmain_clone = "{repo}"\nworktree_root = "{worktrees}"\ncache_db = "{cache / 'query.sqlite'}"\nstate_db = "{cache / 'state.sqlite'}"\n\n[branch]\nprefix = "test"\nbase = "main"\n\n[github.events]\nhost = "127.0.0.1"\nport = {port}\nsecret = "{secret}"\n''',
            encoding="utf-8",
        )
        subprocess.run(["git", "init", "--quiet", str(repo)], check=True, timeout=10)
        stable = install_root / "bin" / "wt"
        shutil.copy2(binary, stable)
        stable.chmod(0o755)

        probe = checked([str(binary), "--_boot-probe"], env=os.environ.copy(), cwd=repo)
        build = probe.stdout.strip().split(":")[1]
        env = os.environ.copy()
        for key in ("WT_REPO_CONFIG", "XDG_STATE_HOME", "XDG_CACHE_HOME", "WT_TMUX_SOCKET", "TMUX", "TMUX_PANE"):
            env.pop(key, None)
        env.update(
            {
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(config_home),
                "WT_CONFIG": str(config_path),
                "WT_INSTALL_ROOT": str(install_root),
            }
        )
        wt = lambda *argv, ok=True: checked([str(binary), *argv], env=env, cwd=repo, ok=ok)
        events_dir = cache / "events"
        events_dir.mkdir(parents=True, exist_ok=True)
        state_path = events_dir / "state.json"

        def daemon_state(pid: int) -> str:
            return json.dumps({"pid": pid, "port": port, "writerSha": build, "startedAt": 1, "lastEventAt": None,
                               "lastFetchAt": None, "eventCount": 0, "lastError": None})

        # Status describes the writer, never the CLI inspecting its state.
        state = json.loads(daemon_state(2147483647))
        state["writerVersion"] = "0.0.1-old-runner"
        state["writerSha"] = state["writerVersionSha"] = "old-runner-build"
        state_path.write_text(json.dumps(state))
        older_status = wt("events", "status").stdout
        assert "  version      0.0.1-old-runner" in older_status, older_status
        assert "  build        old-runner-build" in older_status, older_status
        assert "not running" in older_status, older_status

        # The foreground diagnostic serves loopback with HMAC verification.
        state_path.unlink()
        daemon = subprocess.Popen([str(binary), "events", "serve"], cwd=repo, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                try:
                    state = json.loads(state_path.read_text())
                    if state.get("pid") == daemon.pid:
                        break
                except (OSError, json.JSONDecodeError):
                    pass
                time.sleep(0.05)
            else:
                raise RuntimeError("native events daemon did not write its state")

            version = wt("--version").stdout.split()[1]
            assert state["writerVersion"] == version, state
            assert state["writerVersionSha"] == build, state
            status = wt("events", "status").stdout
            assert f"hosted by pid {daemon.pid}" in status, status
            assert f"  build        {build}" in status, status

            base = f"http://127.0.0.1:{port}"
            with urllib.request.urlopen(base + "/health", timeout=3) as response:
                assert response.status == 200
            ping = b'{"zen":"fixture"}'
            assert request(base + "/webhook", ping, "ping", secret, signature=False) == 401
            assert request(base + "/webhook", ping, "ping", secret) == 200
        finally:
            daemon.send_signal(signal.SIGTERM)
            try:
                daemon.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.communicate(timeout=3)
                raise RuntimeError("events daemon did not stop after SIGTERM")
        print("native events status, loopback and HMAC fixtures passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
