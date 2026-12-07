#!/usr/bin/env python3
"""Drive the wt service's lifecycle with the real binary on a sealed fixture.

Boards start the service, share it, survive its restart, crash, stop and
reconfiguration, and never run a second engine beside a hung one. Every
process this check starts is stopped and its fixture is left for inspection.
"""
import argparse
import errno
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import sqlite3
import struct
import subprocess
import sys
import termios
import threading
import time


class Board:
    """One board in its own pseudo-terminal, read continuously so it never
    blocks on a full terminal."""

    def __init__(self, binary, env, cwd, name):
        self.name = name
        self.output = bytearray()
        self.lock = threading.Lock()
        self.status = None
        self.launched = time.monotonic()
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(cwd)
            os.execve(binary, [binary], env)
        self.pid, self.fd = pid, fd
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 160, 0, 0))
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        while True:
            try:
                ready = select.select([self.fd], [], [], 0.05)[0]
                if not ready:
                    if self.exited():
                        return
                    continue
                data = os.read(self.fd, 65536)
            except OSError as error:
                if error.errno in (errno.EIO, errno.EBADF):
                    return
                raise
            if not data:
                return
            with self.lock:
                self.output.extend(data)

    def text(self):
        with self.lock:
            data = bytes(self.output)
        return re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", data)

    def exited(self):
        if self.status is None:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.status = os.waitstatus_to_exitcode(status)
        return self.status is not None

    def wait_for(self, predicate, timeout, what):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate(self.text()):
                return
            if self.exited():
                break
            time.sleep(0.02)
        raise AssertionError(f"{self.name}: {what} (exit {self.status}); output tail: {self.text()[-600:]!r}")

    def settled(self, timeout=20):
        seen = {"size": -1, "since": time.monotonic()}

        def still(data):
            if len(data) != seen["size"]:
                seen["size"], seen["since"] = len(data), time.monotonic()
            return b"worktrees" in data and time.monotonic() - seen["since"] >= 0.5

        self.wait_for(still, timeout, "board never settled")
        return time.monotonic() - self.launched

    def key(self, data):
        os.write(self.fd, data)

    def quit(self, timeout=15):
        if not self.exited():
            self.key(b"q")
        deadline = time.monotonic() + timeout
        while not self.exited() and time.monotonic() < deadline:
            time.sleep(0.02)
        assert self.exited(), f"{self.name} did not quit"
        return self.status

    def close(self):
        if not self.exited():
            os.kill(self.pid, signal.SIGTERM)
            deadline = time.monotonic() + 5
            while not self.exited() and time.monotonic() < deadline:
                time.sleep(0.02)
            if not self.exited():
                os.kill(self.pid, signal.SIGKILL)
                os.waitpid(self.pid, 0)
        try:
            os.close(self.fd)
        except OSError:
            pass


def wait(predicate, timeout, what):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(f"timed out: {what}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    root = args.output.resolve()
    binary = str(args.binary.resolve())
    spec = importlib.util.spec_from_file_location("wt_perf", Path(__file__).with_name("perf-baseline.py"))
    fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixture)
    main_clone, home, config = fixture.fixture(root, 2)
    tools = {str(Path(found).parent) for found in map(shutil.which, ("git", "tmux", "ps", "lsof")) if found}
    tmux_tmp = root / "tmux"
    tmux_tmp.mkdir()
    # Sealed: nothing of the caller's environment, so no real configuration,
    # state or session can be reached.
    env = {
        "HOME": str(home), "WT_CONFIG": str(config), "TERM": "xterm-256color", "LANG": "en_US.UTF-8",
        "PATH": os.pathsep.join([str(root / "fixture-bin"), *sorted(tools), "/usr/bin", "/bin", "/usr/sbin", "/sbin"]),
        "SHELL": "/bin/sh", "TMUX_TMPDIR": str(tmux_tmp), "WT_TMUX_SOCKET": f"wt-native-service-{os.getpid()}",
        "WT_UPDATE": "off", "WT_SKILLS": "off", "WT_GITHUB": "off", "WT_AUTOMATIONS": "off",
        "WT_SERVICE": "on",
    }
    boards = []
    helpers = []
    started = time.monotonic()
    result = {}

    def wt(*argv, extra=None, timeout=90, check=True):
        done = subprocess.run([binary, *argv], env=dict(env, **(extra or {})), cwd=main_clone,
                              capture_output=True, text=True, timeout=timeout)
        if check:
            assert done.returncode == 0, f"wt {' '.join(argv)} failed: {done.stdout}{done.stderr}"
        return done

    def status():
        return json.loads(wt("service", "status", "--json").stdout)

    def service_pids():
        """`wt service run` processes of this fixture: this binary, its
        working directory the fixture's main clone."""
        listed = subprocess.run(["ps", "-Ao", "pid=,command="], capture_output=True, text=True).stdout
        pids = [int(line.split(None, 1)[0]) for line in listed.splitlines()
                if line.split(None, 1)[1:] == [f"{binary} service run"]]
        mine = []
        for pid in pids:
            if Path("/proc").is_dir():
                try:
                    cwd = os.readlink(f"/proc/{pid}/cwd")
                except OSError:
                    continue
            else:
                listed = subprocess.run(["lsof", "-a", "-d", "cwd", "-p", str(pid), "-Fn"],
                                        capture_output=True, text=True).stdout
                cwd = next((line[1:] for line in listed.splitlines() if line.startswith("n")), "")
            if cwd in (str(main_clone), str(main_clone.resolve())):
                mine.append(pid)
        return mine

    def one_service():
        pids = service_pids()
        assert len(pids) == 1, f"expected one service, found {pids}"
        return pids[0]

    def board(name, extra=None):
        launched = Board(binary, dict(env, **(extra or {})), main_clone, name)
        boards.append(launched)
        return launched

    def attached(count):
        return wait(lambda: (lambda s: s["running"] and s["answering"] and s["boards"] == count and s)(status()),
                    20, f"{count} board(s) attached")

    def stored_titles():
        with sqlite3.connect(f"file:{root / 'state/wt.sqlite'}?mode=ro", uri=True) as state:
            records = [json.loads(row[0]) for row in state.execute("SELECT data FROM repository_state")]
        return {record.get("slugs", {}).get(slug, {}).get("manualTitle")
                for record in records for slug in record.get("slugs", {})}

    def title_lands(on, text):
        on.key(b"t\x15" + text.encode() + b"\r")
        wait(lambda: text in stored_titles(), 15, f"title {text!r} written through the service")

    def connected_ms():
        best = []
        for log in root.rglob("wt-native.*.log"):
            for line in log.read_text(errors="replace").splitlines():
                if "board connected to the wt service" in line:
                    try:
                        best.append(json.loads(line)["fields"]["ms"])
                    except (ValueError, KeyError):
                        pass
        return best

    def service_dir():
        dirs = list((home / ".local/state/wt/service").iterdir())
        assert len(dirs) == 1, dirs
        return dirs[0]

    try:
        # 1. A board starts the service itself; a second one shares it.
        a = board("a")
        a.settled()
        first = one_service()
        result["cold_start_to_connected_ms"] = connected_ms()[0]
        b = board("b")
        b.settled()
        assert one_service() == first, "a second board started a second service"
        attached(2)
        result["warm_connect_ms"] = connected_ms()[-1]
        # 2. Quitting a board leaves the service running (keep_running).
        assert b.quit() == 0
        s = attached(1)
        assert s["keep_running"] is True and s["pid"] == first and s["config_matches"] is True
        # 3. Restart with a board attached: the board comes back on its own.
        began = time.monotonic()
        wt("service", "restart")
        restarted = one_service()
        assert restarted != first
        attached(1)
        result["restart_to_reconnected_ms"] = round((time.monotonic() - began) * 1000)
        title_lands(a, "After restart")
        # 4. kill -9: the board starts the service again and keeps working.
        os.kill(restarted, signal.SIGKILL)
        began = time.monotonic()
        revived = wait(lambda: (lambda pids: pids and pids[0] != restarted and pids[0])(service_pids()),
                       20, "the board started the service after a crash")
        attached(1)
        result["crash_to_reconnected_ms"] = round((time.monotonic() - began) * 1000)
        assert one_service() == revived
        title_lands(a, "After crash")
        # 5. A config edit and a new board restart the service; the old
        # board reconnects without asking for another restart.
        with config.open("a") as edited:
            edited.write("[maintenance]\nenabled = false\n")
        c = board("c")
        c.settled()
        reconfigured = one_service()
        assert reconfigured != revived, "a changed configuration did not restart the service"
        s = attached(2)
        assert s["config_matches"] is True
        assert c.quit() == 0
        attached(1)
        # 6. stop, then start: the board says how, waits, and comes back
        # without starting the service itself.
        wt("service", "stop")
        assert service_pids() == [] and status()["running"] is False
        a.wait_for(lambda text: b"wt service start" in text, 10, "the board never said the service was stopped")
        time.sleep(1)
        assert service_pids() == [], "a board started a stopped service"
        wt("service", "start")
        attached(1)
        title_lands(a, "After start")
        # 7. status names the service; logs prints its output.
        s = status()
        assert s["source"] == "socket" and s["pid"] == one_service() and s["manager"] == "none"
        assert "serving" in wt("service", "logs").stdout
        assert a.quit() == 0
        attached(0)
        wt("service", "stop")
        # 8. keep_running = false: the service leaves after its linger.
        with config.open("a") as edited:
            edited.write("[service]\nkeep_running = false\n")
        linger = {"WT_SERVICE_LINGER_MS": "1500"}
        d = board("d", linger)
        d.settled()
        lingering = one_service()
        assert status()["keep_running"] is False
        assert d.quit() == 0
        quit_at = time.monotonic()
        wait(lambda: lingering not in service_pids(), 15, "an idle service with keep_running = false left")
        result["linger_exit_s"] = round(time.monotonic() - quit_at, 1)
        # 9. Two boards launched together end with one service, both on it.
        e, f = board("e", linger), board("f", linger)
        e.settled()
        f.settled()
        one_service()
        attached(2)
        assert e.quit() == 0 and f.quit() == 0
        wait(lambda: not service_pids(), 15, "the shared service left after its linger")
        # 10. A deleted state directory ends the service.
        wt("service", "start", extra={"WT_SERVICE_SELF_CHECK_MS": "300"})
        orphaned = one_service()
        shutil.rmtree(service_dir())
        wait(lambda: orphaned not in service_pids(), 10, "the service left after its state directory was deleted")
        # 11. A process that holds the lock and never answers: the board
        # names it and exits; it never runs a second engine beside it.
        holder_dir = Path(status()["log"]).parent
        holder_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(holder_dir, 0o700)
        hung = subprocess.Popen([sys.executable, "-c",
                                 "import fcntl, json, os, sys, time\n"
                                 "lock = open(sys.argv[1] + '/service.lock', 'a')\n"
                                 "fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
                                 "json.dump({'pid': os.getpid(), 'build': 'hung', 'version': 'hung', 'started_at_ms': int(time.time() * 1000), 'config': ''}, open(sys.argv[1] + '/state.json', 'w'))\n"
                                 "print('held', flush=True)\n"
                                 "time.sleep(600)\n", str(holder_dir)],
                                stdout=subprocess.PIPE, text=True)
        helpers.append(hung)
        assert hung.stdout.readline().strip() == "held"
        g = board("g", {"WT_SERVICE_START_WAIT_MS": "2000"})
        g.wait_for(lambda _: g.exited(), 15, "the board did not give up on a hung service")
        assert g.status != 0, "the board exited cleanly beside a hung service"
        assert f"pid {hung.pid}".encode() in g.text() and b"wt service restart" in g.text(), g.text()[-400:]
        assert service_pids() == [], "a service started beside a hung lock holder"
        result.update(
            ok=True,
            runtime_s=round(time.monotonic() - started, 1),
            covered=["auto-start", "shared", "keep_running", "restart+reconnect", "kill -9 restart",
                     "config restart", "stop/start", "status/logs", "linger exit", "concurrent start",
                     "state dir self-check", "hung lock holder"],
        )
        (root / "result.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps(result))
    finally:
        for launched in boards:
            launched.close()
            (root / f"board-{launched.name}.txt").write_bytes(launched.text())
        for helper in helpers:
            helper.kill()
            helper.wait()
        for pid in service_pids():
            os.kill(pid, signal.SIGTERM)
        wait(lambda: not service_pids(), 20, "fixture services stopped")
        subprocess.run(["tmux", "-L", env["WT_TMUX_SOCKET"], "kill-server"], env=env, capture_output=True)


if __name__ == "__main__":
    main()
