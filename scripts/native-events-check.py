#!/usr/bin/env python3
"""Exercise native GitHub events with isolated config and fake launchd tools.

The listener runs inside the wt service now (scripts/native-service-check.py
covers that); this check covers retiring the legacy launch agent safely and
the foreground "wt events serve" diagnostic over loopback.
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import os
import plistlib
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
        fake_bin = root / "fake-bin"
        for directory in (home, config_home / "wt", cache, repo, worktrees, install_root / "bin", fake_bin):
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

        plutil = fake_bin / "plutil"
        plutil.write_text(
            "#!/usr/bin/env python3\n"
            "import json, plistlib, sys\n"
            "with open(sys.argv[-1], 'rb') as f: print(json.dumps(plistlib.load(f)))\n",
            encoding="utf-8",
        )
        # A fake launchctl: the real one is never reached from this check.
        launchctl = fake_bin / "launchctl"
        launchctl.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, pathlib, plistlib, sys, time\n"
            "log = pathlib.Path(os.environ['WT_TEST_LAUNCH_LOG'])\n"
            "action = sys.argv[1] if len(sys.argv) > 1 else ''\n"
            "state_file = pathlib.Path(os.environ['WT_TEST_LAUNCH_STATE'])\n"
            "loaded = state_file.exists()\n"
            "if action != 'list':\n"
            " with log.open('a') as f: f.write(' '.join(sys.argv[1:]) + '\\n')\n"
            "if action == 'list':\n"
            " print('PID Status Label')\n"
            " if os.environ.get('WT_TEST_LIST_MODE') == 'malformed': print('bad row format')\n"
            " elif loaded: print('- 0 com.wt.events')\n"
            " sys.exit(0)\n"
            "if action == 'unload':\n"
            " mode = os.environ.get('WT_TEST_UNLOAD_MODE', 'success')\n"
            " if mode == 'fail-loaded' and loaded:\n"
            "  print('simulated unload failure', file=sys.stderr); sys.exit(1)\n"
            " if mode == 'fail-absent' and not loaded:\n"
            "  print('service was not loaded', file=sys.stderr); sys.exit(1)\n"
            " state_file.unlink(missing_ok=True)\n"
            " sys.exit(0)\n"
            "if action == 'load':\n"
            " # Loading records this check's own process as the daemon, on the build under test.\n"
            " state_file.write_text('loaded')\n"
            " events = pathlib.Path(os.environ['WT_TEST_EVENTS_DIR']); events.mkdir(parents=True, exist_ok=True)\n"
            " state = {'pid': int(os.environ['WT_TEST_PID']), 'port': 8765, 'writerSha': os.environ['WT_TEST_BUILD'], 'startedAt': int(time.time() * 1000), 'lastEventAt': None, 'lastFetchAt': None, 'eventCount': 0, 'lastError': None}\n"
            " (events / 'state.json').write_text(json.dumps(state))\n"
            " sys.exit(0)\n"
            "print('unexpected launchctl ' + action, file=sys.stderr); sys.exit(1)\n",
            encoding="utf-8",
        )
        plutil.chmod(0o755)
        launchctl.chmod(0o755)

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
                # Retirement is what an enabled service does; the disabled
                # section below switches this off.
                "WT_SERVICE": "on",
                "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}",
                "WT_TEST_LAUNCH_LOG": str(root / "launchctl.log"),
                "WT_TEST_LAUNCH_STATE": str(root / "launchd-loaded"),
                "WT_TEST_EVENTS_DIR": str(cache / "events"),
                "WT_TEST_PID": str(os.getpid()),
                "WT_TEST_BUILD": build,
            }
        )
        wt = lambda *argv, ok=True: checked([str(binary), *argv], env=env, cwd=repo, ok=ok)
        plist_path = home / "Library" / "LaunchAgents" / "com.wt.events.plist"
        events_dir = cache / "events"
        events_dir.mkdir(parents=True, exist_ok=True)
        state_path = events_dir / "state.json"
        log = root / "launchctl.log"

        def daemon_state(pid: int) -> str:
            return json.dumps({"pid": pid, "port": port, "writerSha": build, "startedAt": 1, "lastEventAt": None,
                               "lastFetchAt": None, "eventCount": 0, "lastError": None})

        owned = {
            "Label": "com.wt.events",
            "ProgramArguments": [str(stable), "events", "serve"],
            "EnvironmentVariables": {"WT_CONFIG": str(config_path.resolve()), "WT_REPO_CONFIG": ""},
            "StandardOutPath": str(events_dir / "daemon.out.log"),
            "StandardErrorPath": str(events_dir / "daemon.err.log"),
        }

        def install_legacy(plist: dict, *, loaded: bool, pid: int = 2147483647) -> bytes:
            plist_path.parent.mkdir(parents=True, exist_ok=True)
            plist_path.write_bytes(plistlib.dumps(plist))
            state_path.write_text(daemon_state(pid))
            loaded_file = root / "launchd-loaded"
            if loaded:
                loaded_file.write_text("loaded")
            else:
                loaded_file.unlink(missing_ok=True)
            return plist_path.read_bytes()

        # Nothing installed: install and uninstall say so and touch nothing.
        installed = wt("events", "install").stdout
        assert "no legacy GitHub events launch agent" in installed and "inside the wt service" in installed, installed
        assert "no legacy" in wt("events", "uninstall").stdout
        assert not log.exists(), "launchctl ran with no agent installed"

        # This configuration's agent is unloaded and removed.
        install_legacy(owned, loaded=True)
        retired = wt("events", "install").stdout
        assert "retired the legacy launch agent" in retired, retired
        assert not plist_path.exists()
        assert log.read_text().splitlines()[-1] == "unload -w " + str(plist_path)

        # Another configuration's agent is left alone.
        foreign = dict(owned, EnvironmentVariables={"WT_CONFIG": str(root / "other.toml"), "WT_REPO_CONFIG": ""})
        before = install_legacy(foreign, loaded=True)
        refused = wt("events", "uninstall", ok=False)
        assert "belongs to another configuration" in refused.stderr, refused.stderr
        assert plist_path.read_bytes() == before, "a foreign launch agent must remain untouched"

        # A failed unload, or an unreadable job table, keeps the plist.
        before = install_legacy(owned, loaded=True)
        env["WT_TEST_UNLOAD_MODE"] = "fail-loaded"
        failed = wt("events", "uninstall", ok=False)
        assert "plist was left in place" in failed.stderr, failed.stderr
        assert plist_path.read_bytes() == before
        env["WT_TEST_UNLOAD_MODE"] = "success"
        env["WT_TEST_LIST_MODE"] = "malformed"
        malformed = wt("events", "uninstall", ok=False)
        assert "job state is unknown" in malformed.stderr, malformed.stderr
        assert plist_path.read_bytes() == before
        del env["WT_TEST_LIST_MODE"]

        # A missing launchd row does not permit removal while the recorded
        # daemon lives.
        install_legacy(owned, loaded=False, pid=os.getpid())
        state_path.write_text(json.dumps(dict(json.loads(daemon_state(os.getpid())), startedAt=int(time.time() * 1000))))
        live = wt("events", "uninstall", ok=False)
        assert "recorded daemon PID(s) are still alive" in live.stderr, live.stderr
        assert plist_path.exists()

        # A failed unload is harmless once launchd confirms the job is
        # absent and the recorded PID is dead.
        install_legacy(owned, loaded=False)
        env["WT_TEST_UNLOAD_MODE"] = "fail-absent"
        wt("events", "uninstall")
        assert not plist_path.exists()
        env["WT_TEST_UNLOAD_MODE"] = "success"

        # The listener runs inside the service: stop explains and refuses.
        stopped = wt("events", "stop", ok=False)
        assert "stops with it" in stopped.stdout, stopped.stdout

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
        # With the service disabled the launch agent still hosts the
        # listener: install, start, restart, reconcile and uninstall operate
        # it as before the service.
        env["WT_SERVICE"] = "off"
        log.unlink(missing_ok=True)
        state_path.unlink(missing_ok=True)
        wt("events", "install")
        plist = plistlib.loads(plist_path.read_bytes())
        assert plist["ProgramArguments"] == [str(stable), "events", "serve"], plist
        assert not log.exists(), "install loaded the agent"
        wt("events", "start")
        assert log.read_text().splitlines()[-1] == "load -w " + str(plist_path)
        assert json.loads(state_path.read_text())["pid"] == os.getpid()
        assert "launch agent" in wt("events", "status").stdout
        # An update moves a stale agent onto the installed build.
        state_path.write_text(daemon_state(2147483647).replace(build, "old-build"))
        reconciled = wt("service", "reconcile").stdout
        assert f"restarted GitHub events daemon on build {build}" in reconciled, reconciled
        assert plist_path.exists(), "the disabled service's reconcile retired the agent"
        assert log.read_text().splitlines()[-2:] == ["unload -w " + str(plist_path), "load -w " + str(plist_path)]
        assert wt("service", "reconcile").stdout == "", "reconcile spoke with the agent current"
        # The fake load names this check as the daemon; an unload waits for
        # a live recorded daemon, so each step starts from an exited one.
        state_path.write_text(daemon_state(2147483647))
        wt("events", "restart")
        state_path.write_text(daemon_state(2147483647))
        wt("events", "stop")
        assert log.read_text().splitlines()[-1] == "unload -w " + str(plist_path)
        state_path.write_text(daemon_state(2147483647))
        wt("events", "uninstall")
        assert not plist_path.exists()
        print("native events loopback, HMAC, legacy launch agent retirement and service-disabled agent fixtures passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
