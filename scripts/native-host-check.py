#!/usr/bin/env python3
"""Exercise the native shared-host line protocol in isolated repositories."""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import importlib.util
from pathlib import Path
import select
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from typing import Any


ROOT = Path(__file__).resolve().parents[1]
PROTOCOL = 8


def run(argv: list[str], *, cwd: Path, env: dict[str, str], timeout: float = 20) -> str:
    result = subprocess.run(
        argv, cwd=cwd, env=env, text=True, capture_output=True, timeout=timeout
    )
    if result.returncode:
        raise AssertionError(
            f"{argv!r} exited {result.returncode}\nstdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )
    return result.stdout


def git(argv: list[str], *, cwd: Path, env: dict[str, str]) -> None:
    subprocess.run(argv, cwd=cwd, env=env, check=True, capture_output=True, timeout=20)


def toml_string(value: str) -> str:
    return json.dumps(value)


def make_host(root: Path, name: str, binary: Path, token: str) -> dict[str, Any]:
    host_root = root / name
    home = host_root / "home"
    main = host_root / "main"
    worktree_root = host_root / "worktrees"
    for path in (home, main.parent, worktree_root):
        path.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, HOME=str(home), GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null")
    for key in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"):
        env.pop(key, None)
    for key in ("TMUX", "TMUX_PANE"):
        env.pop(key, None)
    git(["git", "init", "-b", "main", str(main)], cwd=host_root, env=env)
    git(["git", "-C", str(main), "config", "user.name", "native host fixture"], cwd=host_root, env=env)
    git(
        ["git", "-C", str(main), "config", "user.email", "host-fixture@example.invalid"],
        cwd=host_root,
        env=env,
    )
    (main / "fixture.txt").write_text(f"isolated repository {name}\n", encoding="utf-8")
    git(["git", "-C", str(main), "add", "fixture.txt"], cwd=host_root, env=env)
    git(["git", "-C", str(main), "commit", "-m", "fixture"], cwd=host_root, env=env)
    checkout = worktree_root / "same-slug"
    git(
        ["git", "-C", str(main), "worktree", "add", "-b", "fixture/same-slug", str(checkout), "main"],
        cwd=host_root,
        env=env,
    )

    socket_name = f"wt-host-check-{token}-{name}"
    config = main / ".wt.toml"
    config.write_text(
        "\n".join(
            [
                "[paths]",
                f"main_clone = {toml_string(str(main))}",
                f"worktree_root = {toml_string(str(worktree_root))}",
                f"cache_db = {toml_string(str(host_root / 'cache.sqlite'))}",
                f"state_db = {toml_string(str(host_root / 'state.sqlite'))}",
                f"log_dir = {toml_string(str(host_root / 'logs'))}",
                f"lock_dir = {toml_string(str(host_root / 'locks'))}",
                "",
                "[branch]",
                "prefix = 'fixture'",
                "base = 'main'",
                "",
                "[instance]",
                "role = 'worker'",
                "",
                "[tmux]",
                f"socket = {toml_string(socket_name)}",
                "",
            ]
        ),
        encoding="utf-8",
    )
    env.update(
        {
            "WT_CONFIG": str(config),
            "WT_REPO_CONFIG": str(config),
            "XDG_CONFIG_HOME": str(home / "xdg-config"),
            "XDG_CACHE_HOME": str(home / "xdg-cache"),
            "XDG_STATE_HOME": str(home / "xdg-state"),
            "WT_UPDATE": "off",
            "WT_SKILLS": "off",
            "WT_GITHUB": "off",
            "WT_AUTOMATIONS": "off",
            "GIT_TERMINAL_PROMPT": "0",
        }
    )
    for directory in ("XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
        Path(env[directory]).mkdir(parents=True, exist_ok=True)
    return {
        "name": name,
        "root": host_root,
        "home": home,
        "main": main,
        "checkout": checkout,
        "config": config,
        "env": env,
        "socket": socket_name,
        "binary": binary,
        "stderr": host_root / "host.stderr.log",
    }


class HostProcess:
    def __init__(self, host: dict[str, Any]):
        self.host = host
        self.started_at = time.time()
        self.stderr_file = host["stderr"].open("wb")
        self.process = subprocess.Popen(
            [str(host["binary"]), "_host"],
            cwd=host["main"],
            env=host["env"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.stderr_file,
            start_new_session=True,
            bufsize=0,
        )
        assert self.process.stdin is not None and self.process.stdout is not None
        self.input = self.process.stdin
        self.output = self.process.stdout
        self.buffer = bytearray()
        self.last_snapshot: dict[str, Any] | None = None

    def stderr(self) -> str:
        self.stderr_file.flush()
        return self.host["stderr"].read_text(errors="replace")[-8000:]

    def retain_crash_report(self) -> None:
        if sys.platform != "darwin" or self.process.returncode is None or self.process.returncode >= 0:
            return
        # ReportCrash writes asynchronously. Only inspect fresh reports for our
        # executable and copy a report after its embedded PID matches this child.
        deadline = time.monotonic() + 5
        directories = (
            Path.home() / "Library/Logs/DiagnosticReports",
            Path("/Library/Logs/DiagnosticReports"),
        )
        while True:
            for directory in directories:
                for path in directory.glob(f"{self.host['binary'].name}*"):
                    try:
                        if path.suffix not in (".ips", ".crash") or path.stat().st_mtime < self.started_at:
                            continue
                        report = path.read_text(errors="replace")
                        if path.suffix == ".ips":
                            decoder = json.JSONDecoder()
                            rest = report.lstrip()
                            matches = False
                            while rest:
                                value, end = decoder.raw_decode(rest)
                                matches |= isinstance(value, dict) and value.get("pid") == self.process.pid
                                rest = rest[end:].lstrip()
                        else:
                            matches = re.search(rf"^Process:.*\[{self.process.pid}\]\s*$", report, re.MULTILINE) is not None
                        if matches:
                            destination = self.host["root"] / path.name
                            shutil.copy2(path, destination)
                            print(f"retained host crash report: {destination}", file=sys.stderr)
                            return
                    except (OSError, ValueError):
                        # An incomplete report may finish during the bounded wait.
                        continue
            if time.monotonic() >= deadline:
                print(f"no crash report available for host pid {self.process.pid}", file=sys.stderr)
                return
            time.sleep(0.1)

    def send(self, frame: dict[str, Any], *, fragmented: bool = False) -> None:
        payload = json.dumps(frame, separators=(",", ":")).encode() + b"\n"
        if fragmented:
            cuts = (1, 4, 11, max(12, len(payload) // 2), len(payload))
            start = 0
            for end in cuts:
                end = min(end, len(payload))
                if end > start:
                    self.input.write(payload[start:end])
                    self.input.flush()
                    time.sleep(0.003)
                    start = end
            if start < len(payload):
                self.input.write(payload[start:])
                self.input.flush()
        else:
            self.input.write(payload)
            self.input.flush()

    def read(self, timeout: float = 10) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        while b"\n" not in self.buffer:
            if self.process.poll() is not None:
                self.retain_crash_report()
                raise AssertionError(
                    f"host {self.host['name']} exited {self.process.returncode}: {self.stderr()}"
                )
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"timed out reading host {self.host['name']}: {self.stderr()}")
            ready, _, _ = select.select([self.output], [], [], remaining)
            if not ready:
                continue
            chunk = os.read(self.output.fileno(), 64 * 1024)
            if not chunk:
                # EOF can win the race with poll() observing process exit.
                # Capture the actual status so a signal/crash is distinguishable
                # from a host that deliberately closed only its protocol stream.
                try:
                    code: int | str = self.process.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    code = "still running"
                self.retain_crash_report()
                cause = (
                    signal.Signals(-code).name
                    if isinstance(code, int) and code < 0
                    else str(code)
                )
                raise EOFError(
                    f"host {self.host['name']} pid {self.process.pid} closed stdout "
                    f"(exit {cause}, fixture {self.host['root']}): {self.stderr()}"
                )
            self.buffer.extend(chunk)
            if len(self.buffer) > 8 * 1024 * 1024:
                raise AssertionError("host protocol frame exceeded the fixture's 8 MiB bound")
        line, _, rest = self.buffer.partition(b"\n")
        self.buffer[:] = rest
        frame = json.loads(line)
        if (snapshot := snapshot_frame(frame)) is not None:
            self.last_snapshot = snapshot
        return frame

    def read_available(self, timeout: float) -> list[dict[str, Any]]:
        frames: list[dict[str, Any]] = []
        deadline = time.monotonic() + timeout
        while True:
            if b"\n" in self.buffer:
                line, _, rest = self.buffer.partition(b"\n")
                self.buffer[:] = rest
                frames.append(json.loads(line))
                continue
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return frames
            ready, _, _ = select.select([self.output], [], [], remaining)
            if not ready:
                return frames
            chunk = os.read(self.output.fileno(), 64 * 1024)
            if not chunk:
                return frames
            self.buffer.extend(chunk)

    def hello(self, *, protocol: int = PROTOCOL, fragmented: bool = False) -> dict[str, Any]:
        self.send({"Hello": {"protocol": protocol}}, fragmented=fragmented)
        return self.read()

    def wait(self, predicate, timeout: float = 12) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            frame = self.read(max(0.05, deadline - time.monotonic()))
            if predicate(frame):
                return frame
        raise TimeoutError(f"host {self.host['name']} did not publish the expected frame")

    def command(self, command_id: int, action: dict[str, Any], *, fragmented: bool = False) -> dict[str, Any]:
        self.send({"Command": {"id": command_id, "action": action}}, fragmented=fragmented)
        return self.wait(lambda frame: "Reply" in frame and frame["Reply"].get("id") == command_id)

    def close(self) -> None:
        if self.process.poll() is None:
            try:
                self.input.close()
            except OSError:
                pass
            try:
                self.process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                os.killpg(self.process.pid, signal.SIGTERM)
                try:
                    self.process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    os.killpg(self.process.pid, signal.SIGKILL)
                    self.process.wait(timeout=3)
        self.stderr_file.close()


def snapshot_frame(frame: dict[str, Any]) -> dict[str, Any] | None:
    value = frame.get("Snapshot")
    if not isinstance(value, dict):
        return None
    return value


def row(snapshot: dict[str, Any], key: str) -> dict[str, Any] | None:
    board = snapshot.get("board")
    rows = board.get("rows") if isinstance(board, dict) else None
    if not isinstance(rows, list):
        return None
    return next((item for item in rows if isinstance(item, dict) and item.get("key") == key), None)


def wait_snapshot(host: HostProcess, predicate, timeout: float = 12) -> dict[str, Any]:
    # Snapshot and reply are independent messages. A ready snapshot can arrive
    # while command() is waiting for its reply; it must not be discarded.
    if host.last_snapshot is not None and predicate(host.last_snapshot):
        return host.last_snapshot
    frame = host.wait(lambda value: (snap := snapshot_frame(value)) is not None and predicate(snap), timeout)
    return frame["Snapshot"]


def send_title(host: HostProcess, command_id: int, title: str, *, fragmented: bool = False) -> None:
    reply = host.command(
        command_id,
        {"SetTitle": {"key": "same-slug", "title": title}},
        fragmented=fragmented,
    )
    result = reply["Reply"]["reply"]
    assert not result["failed"], result
    snapshot = wait_snapshot(
        host,
        lambda value: row(value, "same-slug") is not None
        and row(value, "same-slug").get("title") == title,
    )
    assert row(snapshot, "same-slug")["title"] == title


def check_mismatched_protocol(binary: Path, host: dict[str, Any]) -> None:
    process = subprocess.Popen(
        [str(binary), "_host"],
        cwd=host["main"],
        env=host["env"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )
    assert process.stdin is not None and process.stdout is not None and process.stderr is not None
    process.stdin.write(json.dumps({"Hello": {"protocol": PROTOCOL + 1}}).encode() + b"\n")
    process.stdin.flush()
    try:
        code = process.wait(timeout=8)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        process.wait(timeout=3)
        raise AssertionError("host did not reject a mismatched protocol")
    stdout = process.stdout.read().decode(errors="replace")
    stderr = process.stderr.read().decode(errors="replace")
    assert code != 0, (stdout, stderr)
    assert not stdout.strip(), stdout
    assert "protocol mismatch" in stderr.lower(), stderr


def check_active_action_survives_remote_runtime_upgrade(
    host: dict[str, Any], root: Path, binary: Path, owned_servers: list[subprocess.Popen]
) -> None:
    tmux = shutil.which("tmux")
    if not tmux:
        raise RuntimeError("tmux is required for the native host fixture")
    run_id = "fixture0001"
    run_dir = host["root"] / "logs" / "actions" / run_id
    run_dir.mkdir(parents=True)
    run_dir = run_dir.resolve()
    pid_file = root / f"{host['name']}-action-child.pid"
    action_command = [
        "/bin/sh",
        "-c",
        # Renamed into place: the check reads the pid as soon as the file
        # exists, and a plain redirect shows it empty for a moment.
        f"printf 'native-host-action-ready\\n'; echo $$ > {shlex.quote(str(pid_file))}.pending; "
        f"mv {shlex.quote(str(pid_file))}.pending {shlex.quote(str(pid_file))}; exec sleep 900",
    ]
    meta = {
        "version": 1,
        "slug": "same-slug",
        "runId": run_id,
        "actionKey": "same-slug",
        "kind": "shell",
        "actionId": "fixture",
        "actionName": "Native host fixture action",
        "prompt": "",
        "affects": [],
        "startedAt": 1,
        "status": "ambiguous",
        "extra": {},
    }
    job = {
        "version": 1,
        "request": {
            "actionKey": "same-slug",
            "slug": "same-slug",
            "actionId": "fixture",
            "actionName": "Native host fixture action",
            "prompt": "",
            "kind": "shell",
            "command": action_command,
            "cwd": str(host["checkout"]),
            "affects": [],
            "configSelectors": {
                "WT_CONFIG": str(host["config"]),
                "WT_REPO_CONFIG": str(host["config"]),
            },
        },
        "run": {
            "meta": meta,
            "runDir": str(run_dir),
            "command": action_command,
            "cwd": str(host["checkout"]),
        },
        "session": "native-host-active-action",
    }
    (run_dir / "job.json").write_text(json.dumps(job), encoding="utf-8")
    (run_dir / "meta.json").write_text(json.dumps(meta), encoding="utf-8")

    worker_command = shlex.join(
        [str(binary), "_action-worker", "--job", str(run_dir / "job.json")]
    )
    command = shlex.join(
        [
            "/bin/sh",
            "-c",
            f"{worker_command}; worker_rc=$?; printf 'worker-exit=%s\\n' \"$worker_rc\"; sleep 120",
        ]
    )
    run(
        [tmux, "-L", host["socket"], "new-session", "-d", "-s", job["session"], command],
        cwd=host["main"],
        env=host["env"],
    )
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if pid_file.is_file() and (run_dir / "stream.log").is_file():
            if "native-host-action-ready" in (run_dir / "stream.log").read_text(errors="replace"):
                break
        if (run_dir / "done.json").exists():
            raise AssertionError(f"fixture action ended before runtime upgrade: {(run_dir / 'done.json').read_text()}")
        time.sleep(0.05)
    else:
        pane = subprocess.run(
            [tmux, "-L", host["socket"], "capture-pane", "-pt", "native-host-active-action"],
            cwd=host["main"],
            env=host["env"],
            text=True,
            capture_output=True,
            timeout=5,
        )
        done = (run_dir / "done.json").read_text(errors="replace") if (run_dir / "done.json").exists() else "<missing>"
        meta_text = (run_dir / "meta.json").read_text(errors="replace") if (run_dir / "meta.json").exists() else "<missing>"
        raise TimeoutError(
            "supervised action did not start; "
            f"pane={pane.stdout!r} pane_error={pane.stderr!r} done={done!r} meta={meta_text!r}"
        )
    child_pid = int(pid_file.read_text(encoding="utf-8"))

    # Reuse the existing private-sshd fixture so this reaches the production
    # content-addressed upload, verification, and publication path.
    fixture_script = ROOT / "scripts/native-remote-check.py"
    spec = importlib.util.spec_from_file_location("native_remote_check", fixture_script)
    assert spec is not None and spec.loader is not None
    remote_fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(remote_fixture)
    worker_home = host["home"]
    server, server_log = remote_fixture.start_isolated_sshd(root, host["config"], worker_home)
    if server is None:
        raise RuntimeError(f"private sshd is required for runtime-upgrade coverage: {server_log.read_text(errors='replace')}")
    owned_servers.append(server)

    controller_home = root / f"{host['name']}-upgrade-controller-home"
    controller_home.mkdir()
    controller_cwd = root / f"{host['name']}-upgrade-controller-cwd"
    controller_cwd.mkdir()
    controller_config = controller_home / "config.toml"
    controller_config.write_text(
        "\n".join(
            [
                "[paths]",
                f"main_clone = {toml_string(str(host['main']))}",
                f"worktree_root = {toml_string(str(host['checkout'].parent))}",
                f"cache_db = {toml_string(str(controller_home / 'cache.sqlite'))}",
                f"state_db = {toml_string(str(controller_home / 'state.sqlite'))}",
                "",
                "[branch]",
                "prefix = 'fixture'",
                "base = 'main'",
                "",
                "[[remotes]]",
                "host = 'fixture-host'",
                "label = 'Fixture worker'",
                f"wt_path = {toml_string(str(binary))}",
                "",
            ]
        ),
        encoding="utf-8",
    )
    ssh_program = shutil.which("ssh")
    if not ssh_program:
        raise RuntimeError("ssh is required for native runtime-upgrade coverage")
    ssh_config = root / "ssh_config"
    ssh_output = run(
        [ssh_program, "-F", str(root / "ssh_config"), "-G", "fixture-host"],
        cwd=controller_cwd,
        env=os.environ.copy(),
    )
    assert "hostname 127.0.0.1\n" in ssh_output, ssh_output
    bin_dir = root / f"{host['name']}-ssh-bin"
    bin_dir.mkdir()
    ssh_wrapper = bin_dir / "ssh"
    ssh_wrapper.write_text(
        "#!" + sys.executable + "\n"
        "import os, sys\n"
        f"os.execve({ssh_program!r}, [{ssh_program!r}, '-F', {str(ssh_config)!r}, *sys.argv[1:]], os.environ)\n",
        encoding="utf-8",
    )
    ssh_wrapper.chmod(0o700)
    controller_env = dict(host["env"])
    for key in ("WT_REPO_CONFIG", "TMUX", "TMUX_PANE"):
        controller_env.pop(key, None)
    controller_env.update(
        {
            "HOME": str(controller_home),
            "WT_CONFIG": str(controller_config),
            "PATH": str(bin_dir) + os.pathsep + os.environ.get("PATH", ""),
            "XDG_CONFIG_HOME": str(controller_home / "xdg-config"),
            "XDG_CACHE_HOME": str(controller_home / "xdg-cache"),
            "XDG_STATE_HOME": str(controller_home / "xdg-state"),
        }
    )
    for key in ("XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
        Path(controller_env[key]).mkdir(parents=True, exist_ok=True)

    candidates = root / f"{host['name']}-candidate-wt"
    candidates.mkdir()
    first = candidates / "wt-v1"
    second = candidates / "wt-v2"
    remote_fixture.stripped_fixture_binary(binary, first)
    shutil.copy2(first, second)
    with second.open("ab") as upgraded:
        upgraded.write(b"fixture-runtime-revision-2\n")

    try:
        for candidate in (first, second):
            run([str(candidate), "remote", "version"], cwd=controller_cwd, env=controller_env, timeout=180)
            run(
                [tmux, "-L", host["socket"], "has-session", "-t", "=native-host-active-action"],
                cwd=host["main"],
                env=host["env"],
            )
            os.kill(child_pid, 0)
            assert not (run_dir / "done.json").exists(), "runtime upgrade terminated the active action"
            current_meta = json.loads((run_dir / "meta.json").read_text(encoding="utf-8"))
            assert current_meta["status"] == "running", current_meta
    finally:
        os.killpg(server.pid, signal.SIGTERM)
        server.wait(timeout=5)
        run([tmux, "-L", host["socket"], "kill-server"], cwd=host["main"], env=host["env"])


def check_removal_completion(root: Path, binary: Path, token: str) -> None:
    for fail in (False, True):
        host = make_host(root, f"removal-{fail}", binary, token)
        # A delayed destroy hook guarantees the worker startup acknowledgement
        # precedes both completion and a late revision-check failure.
        command = "sleep 0.5"
        if fail:
            command += "; printf changed >> fixture.txt"
        with host["config"].open("a") as config:
            config.write("\n[lifecycle]\ndestroy_command = " + toml_string(command) + "\n")
        process = HostProcess(host)
        try:
            process.hello()
            wait_snapshot(process, lambda value: row(value, "same-slug") is not None)
            prepared = process.command(1, {"PrepareRemove": {"key": "same-slug"}})["Reply"]["reply"]
            action = prepared["modal"]["Confirm"]["action"]["Remove"]
            reply = process.command(2, {"Remove": action})["Reply"]["reply"]
            if fail:
                assert reply["failed"], reply
                assert host["checkout"].is_dir(), "failed removal lost checkout"
                assert "changed" in reply["message"].lower(), reply
            else:
                assert not reply["failed"], reply
                assert not host["checkout"].exists(), "success replied before checkout removal"
            jobs = list((host["root"] / "locks" / "destroy-jobs").glob("*.json"))
            assert len(jobs) == 1, jobs
            job = json.loads(jobs[0].read_text())
            assert job["state"] == ("failed" if fail else "succeeded"), job
        finally:
            process.close()


def check_board_through_remote(root: Path, binary: Path, token: str, mode: str,
                               owned_servers: list[subprocess.Popen]) -> dict[str, Any]:
    """A board's engine connects to a remote worker and reconnects after the
    connection drops. With the service (the default) the service holds the
    connection and keeps it after the board quits; in-process the board's
    own process holds it and it ends with the board."""
    import native_service
    import pty

    worker = make_host(root, f"board-worker-{mode}", binary, token)
    local = make_host(root, f"board-local-{mode}", binary, token)
    # The controller's own configuration, not the worker-role repository
    # file make_host leaves in the clone, decides this board.
    (local["main"] / ".wt.toml").unlink()
    ssh_root = root / f"board-ssh-{mode}"
    ssh_root.mkdir()
    spec = importlib.util.spec_from_file_location("native_remote_check", ROOT / "scripts/native-remote-check.py")
    assert spec is not None and spec.loader is not None
    remote_fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(remote_fixture)
    # The board provisions the worker with its own executable; a stripped
    # copy of the same build keeps that upload quick.
    binary = remote_fixture.stripped_fixture_binary(binary, ssh_root / "wt")
    server, server_log = remote_fixture.start_isolated_sshd(
        ssh_root, worker["config"], worker["home"], allowed=("_hello", "version", "_host"))
    if server is None:
        raise RuntimeError(f"private sshd is required for board remote coverage: {server_log.read_text(errors='replace')}")
    owned_servers.append(server)
    ssh_program = shutil.which("ssh")
    assert ssh_program, "ssh is required for board remote coverage"
    calls = ssh_root / "ssh-calls.jsonl"
    bin_dir = ssh_root / "bin"
    bin_dir.mkdir()
    wrapper = bin_dir / "ssh"
    # exec keeps the PID, so each record names the ssh process and the
    # process that started it: the engine.
    wrapper.write_text(
        "#!" + sys.executable + "\n"
        "import json, os, sys\n"
        f"with open({str(calls)!r}, 'a') as log: log.write(json.dumps({{'pid': os.getpid(), 'ppid': os.getppid(), 'argv': sys.argv[1:]}}) + '\\n')\n"
        f"os.execve({ssh_program!r}, [{ssh_program!r}, '-F', {str(ssh_root / 'ssh_config')!r}, *sys.argv[1:]], os.environ)\n",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    home = root / f"board-controller-{mode}"
    home.mkdir()
    config = home / "config.toml"
    config.write_text("\n".join([
        "[paths]",
        f"main_clone = {toml_string(str(local['main']))}",
        f"worktree_root = {toml_string(str(local['checkout'].parent))}",
        f"cache_db = {toml_string(str(home / 'cache.sqlite'))}",
        f"state_db = {toml_string(str(home / 'state.sqlite'))}",
        f"lock_dir = {toml_string(str(home / 'locks'))}",
        f"log_dir = {toml_string(str(home / 'logs'))}",
        "", "[branch]", "prefix = 'fixture'", "base = 'main'", "",
        "[[remotes]]", "host = 'fixture-host'", "label = 'Fixture worker'",
        f"wt_path = {toml_string(str(binary))}", "",
    ]), encoding="utf-8")
    env = dict(local["env"])
    for key in ("WT_REPO_CONFIG", "TMUX", "TMUX_PANE"):
        env.pop(key, None)
    env.update({
        "HOME": str(home), "WT_CONFIG": str(config), "TERM": "xterm-256color",
        "WT_TMUX_SOCKET": f"wt-host-board-{token}-{mode}",
        "PATH": str(bin_dir) + os.pathsep + os.environ.get("PATH", ""),
        "XDG_CONFIG_HOME": str(home / "xdg-config"), "XDG_CACHE_HOME": str(home / "xdg-cache"),
        "XDG_STATE_HOME": str(home / "xdg-state"),
    })
    for key in ("XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
        Path(env[key]).mkdir(parents=True, exist_ok=True)

    def host_connections() -> list[dict[str, Any]]:
        found = []
        if not calls.exists():
            return found
        for line in calls.read_text().splitlines():
            record = json.loads(line)
            command = record["argv"][-1] if record["argv"] else ""
            if " _remote " not in command:
                continue
            payload = shlex.split(command)[-1]
            decoded = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
            if decoded == ["_host"]:
                found.append(record)
        return found

    def wait_until(predicate, timeout: float, label: str):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            drain()
            value = predicate()
            if value:
                return value
            time.sleep(0.05)
        raise AssertionError(f"timed out: {label}; see {calls} and {home / 'logs'}")

    def alive(pid: int) -> bool:
        return native_service.alive(pid)

    board_pid, terminal = pty.fork()
    if board_pid == 0:
        os.chdir(local["main"])
        os.execve(str(binary), [str(binary)], native_service.board_env(env, mode))
    os.set_blocking(terminal, False)
    reaped = finished = False

    def drain() -> None:
        while select.select([terminal], [], [], 0)[0]:
            try:
                if not os.read(terminal, 65536):
                    return
            except OSError:
                return

    try:
        # Provisioning copies the runtime to the worker first; a loaded
        # machine needs a while for a debug-sized binary.
        first = wait_until(lambda: (host_connections() or [None])[0], 180, "the engine connected to the worker")
        engine = board_pid if mode == "in-process" else next(iter(native_service.recorded_pids(home)), None)
        assert first["ppid"] == engine, f"the remote connection belongs to pid {first['ppid']}, not the engine {engine} ({mode})"
        os.kill(first["pid"], signal.SIGTERM)
        second = wait_until(lambda: next((record for record in host_connections() if record["pid"] != first["pid"]), None),
                            30, "the engine reconnected to the worker")
        assert second["ppid"] == engine, (second, engine)
        drain()
        os.write(terminal, b"q")
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline and not reaped:
            drain()
            done, status = os.waitpid(board_pid, os.WNOHANG)
            if done:
                reaped = True
                assert os.waitstatus_to_exitcode(status) == 0, status
            time.sleep(0.05)
        assert reaped, "the board did not quit"
        if mode == "in-process":
            wait_until(lambda: not alive(second["pid"]), 10, "the in-process board's remote connection ended with it")
        else:
            time.sleep(1)
            assert alive(second["pid"]), "the service dropped its remote connection when the board quit"
        native_service.finish(mode, binary, env, local["main"], home)
        finished = True
        wait_until(lambda: not alive(second["pid"]), 10, "the remote connection ended with the engine")
        return {"mode": mode, "remote_connection_owner": "board" if mode == "in-process" else "service",
                "reconnected": True, "survived_board_quit": mode == "service"}
    finally:
        if not reaped:
            try:
                os.kill(board_pid, signal.SIGKILL)
                os.waitpid(board_pid, 0)
            except (ProcessLookupError, ChildProcessError):
                pass
        os.close(terminal)
        if not finished and mode == "service":
            subprocess.run([str(binary), "service", "stop"], cwd=local["main"], env=env,
                           capture_output=True, timeout=90)
        tmux = shutil.which("tmux")
        for socket_name in (env["WT_TMUX_SOCKET"], worker["socket"], local["socket"]):
            if tmux:
                subprocess.run([tmux, "-L", socket_name, "kill-server"], env=env,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/debug/wt")
    parser.add_argument("--mode", choices=("service", "in-process"), default="service",
                        help="how the board in the remote-connection phase runs its engine")
    parser.add_argument("--board-only", action="store_true",
                        help="run only the board's remote connection and reconnect phase")
    args = parser.parse_args()
    binary = args.binary.resolve()
    if not binary.is_file():
        raise SystemExit(f"native wt binary not found: {binary}")

    token = str(os.getpid())
    with tempfile.TemporaryDirectory(prefix="wt-native-host-check-", dir="/tmp") as temporary:
        root = Path(temporary)
        hosts = [make_host(root, f"host-{index}", binary, token) for index in (1, 2)]
        processes: list[HostProcess] = []
        owned_servers: list[subprocess.Popen] = []
        tmux_sockets: set[str] = {host["socket"] for host in hosts}
        try:
            board = check_board_through_remote(root, binary, token, args.mode, owned_servers)
            print(json.dumps(board), flush=True)
            if args.board_only:
                return
            first, second = (HostProcess(host) for host in hosts)
            processes.extend([first, second])
            for host_process in (first, second):
                hello = host_process.hello(fragmented=True)
                assert "Hello" in hello and hello["Hello"]["protocol"] == PROTOCOL, hello
                assert hello["Hello"].get("build"), hello
                wait_snapshot(
                    host_process,
                    lambda value: value.get("state") in ("Ready", {"Ready": None})
                    and row(value, "same-slug") is not None,
                )

            # Both repositories contain the same slug, but writes stay inside
            # the selected host's independent state database.
            send_title(first, 1, "host one title", fragmented=True)
            status_reply = first.command(
                2,
                {
                    "SetStatus": {
                        "key": "same-slug",
                        "state": "working",
                        "note": "host-local status",
                        "verify_after_merge": None,
                    }
                },
                fragmented=True,
            )
            assert not status_reply["Reply"]["reply"]["failed"], status_reply
            status_snapshot = wait_snapshot(
                first,
                lambda value: (value.get("layout", {}).get("same-slug", {}).get("work") or {}).get("state")
                == "working",
            )
            assert status_snapshot["layout"]["same-slug"]["work"]["state"] == "working"

            prepare = first.command(3, {"PrepareRemove": {"key": "same-slug"}}, fragmented=True)
            prepare_reply = prepare["Reply"]["reply"]
            assert not prepare_reply["failed"], prepare_reply
            assert prepare_reply["modal"] is not None, prepare_reply
            assert hosts[0]["checkout"].is_dir(), "preparing removal must not delete a checkout"

            second_snapshot = wait_snapshot(
                second,
                lambda value: row(value, "same-slug") is not None,
            )
            assert row(second_snapshot, "same-slug").get("title") != "host one title"
            assert second_snapshot["layout"].get("same-slug", {}).get("work") is None

            # Disconnecting one endpoint cannot stop another worker's stream.
            first.close()
            processes.remove(first)
            send_title(second, 1, "host two survives", fragmented=True)
            assert hosts[1]["checkout"].is_dir()

            # A new connection receives durable state as a snapshot, never an
            # old command reply. The id counter starts fresh per connection.
            reconnected = HostProcess(hosts[0])
            processes.append(reconnected)
            hello = reconnected.hello()
            assert hello["Hello"]["protocol"] == PROTOCOL
            restored = wait_snapshot(
                reconnected,
                lambda value: row(value, "same-slug") is not None
                and row(value, "same-slug").get("title") == "host one title",
            )
            assert restored["layout"]["same-slug"]["work"]["state"] == "working"
            unsolicited = reconnected.read_available(0.25)
            assert all("Reply" not in frame for frame in unsolicited), (
                f"reconnect replayed an unsolicited command reply: {unsolicited!r}"
            )

            check_removal_completion(root, binary, token)
            check_mismatched_protocol(binary, hosts[0])
            check_active_action_survives_remote_runtime_upgrade(hosts[0], root, binary, owned_servers)
            print(
                "native host checks passed: fragmented protocol, isolated same-slug state, "
                "title/status writes, non-destructive removal preflight, reconnect, endpoint loss, "
                "removal completion and late failure, protocol rejection, and active-action survival through two remote runtime publications"
            )
        except Exception:
            # CI uploads wt-native-* from RUNNER_TEMP. Preserve diagnostic
            # state before TemporaryDirectory erases the failed host, without
            # copying binaries or transient sockets.
            failure = Path(os.environ.get("RUNNER_TEMP", "/tmp")) / f"wt-native-host-failure-{token}"
            failure.mkdir(parents=True, exist_ok=True)
            for path in root.rglob("*"):
                if path.is_file() and (
                    path.suffix in (".log", ".json", ".toml", ".sqlite", ".ips", ".crash")
                    or path.name.endswith((".sqlite-wal", ".sqlite-shm"))
                ):
                    destination = failure / path.relative_to(root)
                    try:
                        destination.parent.mkdir(parents=True, exist_ok=True)
                        shutil.copy2(path, destination)
                    except OSError as error:
                        # Sources may rotate files while the host is draining.
                        print(f"could not retain {path}: {error}", file=sys.stderr)
            print(f"native host failure diagnostics: {failure}", file=sys.stderr)
            raise
        finally:
            for server in owned_servers:
                if server.poll() is None:
                    os.killpg(server.pid, signal.SIGTERM)
                    try:
                        server.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        os.killpg(server.pid, signal.SIGKILL)
                        server.wait(timeout=3)
            for process in processes:
                process.close()
            tmux = shutil.which("tmux")
            if tmux:
                for socket_name in tmux_sockets:
                    subprocess.run(
                        [tmux, "-L", socket_name, "kill-server"],
                        cwd=root,
                        env=hosts[0]["env"],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        timeout=5,
                    )


if __name__ == "__main__":
    main()
