#!/usr/bin/env python3
"""Drive the wt service's lifecycle with the real binary on a sealed fixture.

Each --part runs on its own fixture, so the native suite runs the three side
by side. boards: boards start the service, share it, survive its restart,
crash, stop and reconfiguration, never run a second engine beside a hung
one, and the events listener runs inside it. update: an installed update
restarts it in place, and (macOS) a launchd login unit manages it. late-wake:
a wake that came due while it was stopped arrives late and says so. Every
process this check starts is stopped and its fixture is left for inspection.
"""
import argparse
import errno
import fcntl
import hashlib
import hmac
import importlib.util
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import urllib.error
import urllib.request

import native_expect as expect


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


def deliver(base, body, secret, signed=True):
    """POST a GitHub ping to the listener, signed as GitHub signs it."""
    request = urllib.request.Request(base + "/webhook", body, method="POST", headers={"X-GitHub-Event": "ping"})
    if signed:
        digest = hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
        request.add_header("X-Hub-Signature-256", f"sha256={digest}")
    try:
        with urllib.request.urlopen(request, timeout=3) as response:
            return response.status
    except urllib.error.HTTPError as error:
        return error.code
    except (urllib.error.URLError, ConnectionError):
        return None


def wait(predicate, timeout, what):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(f"timed out: {what}")


FAKE_LAUNCHCTL = r'''
import json, os, plistlib, pwd, signal, subprocess, sys, time
from pathlib import Path

STATE = Path(__STATE__)


def record(label):
    return STATE / f"{label}.json"


def loaded(label):
    path = record(label)
    if not path.exists():
        return None
    data = json.loads(path.read_text())
    try:
        os.kill(data["supervisor"], 0)
    except OSError:
        path.unlink()
        return None
    return data


def child_pid(label):
    try:
        return int((STATE / f"{label}.pid").read_text())
    except (OSError, ValueError):
        return None


def wait(predicate, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.05)
    return False


def supervise(label, plist_path):
    """launchd's part, with the timing a real one has: run the job, start
    it again after a crash (KeepAlive, honouring SuccessfulExit), drain it
    on SIGTERM (bootout) while still listing it, restart it on SIGHUP
    (kickstart -k), start it on SIGUSR1 (kickstart)."""
    with open(plist_path, "rb") as handle:
        plist = plistlib.load(handle)
    keep = plist.get("KeepAlive")
    user = pwd.getpwuid(os.getuid()).pw_name
    flags = {"stop": False, "restart": False, "start": True}
    signal.signal(signal.SIGTERM, lambda *_: flags.update(stop=True))
    signal.signal(signal.SIGHUP, lambda *_: flags.update(restart=True))
    signal.signal(signal.SIGUSR1, lambda *_: flags.update(start=True))

    def again(code):
        if keep is True:
            return True
        return isinstance(keep, dict) and keep.get("SuccessfulExit") is False and code != 0

    def launch():
        env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "USER": user, "LOGNAME": user,
               "SHELL": (STATE / "shell").read_text().strip(), "TMPDIR": str(STATE / "tmp"),
               "SSH_AUTH_SOCK": str(STATE / "agent.sock"), "XPC_SERVICE_NAME": label,
               **plist.get("EnvironmentVariables", {})}
        (STATE / "tmp").mkdir(exist_ok=True)
        log = open(plist["StandardOutPath"], "ab")
        child = subprocess.Popen(plist["ProgramArguments"], env=env, cwd=plist["WorkingDirectory"],
                                 stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        log.close()
        (STATE / f"{label}.pid").write_text(str(child.pid))
        return child

    def drain(child):
        child.terminate()
        try:
            child.wait(plist.get("ExitTimeOut", 20))
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()

    child = None
    while not flags["stop"]:
        if child is None and (flags["start"] or flags["restart"]):
            flags["start"] = flags["restart"] = False
            child = launch()
        elif child is not None and child.poll() is not None:
            (STATE / f"{label}.pid").unlink(missing_ok=True)
            code, child = child.returncode, None
            with open(STATE / "exits.log", "a") as exits:
                exits.write(f"{code}\n")
            if again(code):
                time.sleep(1)
                flags["start"] = True
        elif child is not None and flags["restart"]:
            drain(child)
            (STATE / f"{label}.pid").unlink(missing_ok=True)
            child = None
        time.sleep(0.05)
    # bootout returned at once; the job stays listed until it has drained.
    (STATE / f"{label}.draining").write_text("")
    if child is not None and child.poll() is None:
        drain(child)
    (STATE / f"{label}.pid").unlink(missing_ok=True)
    # launchd lists a booted-out job for seconds after it exits.
    time.sleep(2)
    record(label).unlink(missing_ok=True)
    (STATE / f"{label}.draining").unlink(missing_ok=True)


def main(argv):
    if argv[0] == "__supervise":
        return supervise(argv[1], argv[2])
    with open(STATE / "calls.log", "a") as calls:
        calls.write(" ".join(argv) + "\n")
    command, rest = argv[0], argv[1:]
    if command == "print":
        if rest[0].count("/") == 1:
            return 0  # the gui/<uid> domain: a GUI login exists
        label = rest[0].rsplit("/", 1)[1]
        if loaded(label) is None:
            print(f"Could not find service \"{label}\" in domain", file=sys.stderr)
            return 113
        print(f"{rest[0]} = {{ state = running; pid = {child_pid(label)} }}")
        return 0
    if command == "bootstrap":
        plist_path = rest[1]
        with open(plist_path, "rb") as handle:
            plist = plistlib.load(handle)
        label = plist["Label"]
        assert plist.get("LimitLoadToSessionType") == "Aqua" and rest[0].startswith("gui/"), plist
        if loaded(label) is not None:
            print("Bootstrap failed: 5: Input/output error", file=sys.stderr)
            return 5
        (STATE / f"{label}.pid").unlink(missing_ok=True)
        supervisor = subprocess.Popen([sys.executable, __file__, "__supervise", label, plist_path],
                                      stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                      stderr=subprocess.DEVNULL, start_new_session=True)
        record(label).write_text(json.dumps({"plist": plist_path, "supervisor": supervisor.pid}))
        wait(lambda: child_pid(label) is not None, 5)
        return 0
    if command in ("bootout", "kickstart"):
        kill = "-k" in rest
        label = [arg for arg in rest if not arg.startswith("-")][0].rsplit("/", 1)[1]
        data = loaded(label)
        if data is None:
            if command == "bootout":
                print("Boot-out failed: 3: No such process", file=sys.stderr)
                return 3
            print(f"Could not find service \"{label}\" in domain", file=sys.stderr)
            return 113
        if command == "bootout":
            os.kill(data["supervisor"], signal.SIGTERM)
            return 0
        # A job still draining after a bootout ignores a kickstart.
        if (STATE / f"{label}.draining").exists():
            return 0
        if kill:
            before = child_pid(label)
            os.kill(data["supervisor"], signal.SIGHUP)
            wait(lambda: child_pid(label) not in (None, before), 75)
        elif child_pid(label) is None:
            os.kill(data["supervisor"], signal.SIGUSR1)
            wait(lambda: child_pid(label) is not None, 5)
        return 0
    print(f"fake launchctl: unsupported {argv}", file=sys.stderr)
    return 64


sys.exit(main(sys.argv[1:]) or 0)
'''


# A Claude Code stand-in for the late-wake check: registers the way Claude
# Code does, plays wt's mod on its inbox and records every message it takes.
FAKE_CLAUDE = r'''
import json, os, sys, time

if sys.argv[1:] == ["--version"]:
    print("2.1.400 (Claude Code)")
    sys.exit(0)
args = sys.argv[1:]
def arg(*names):
    for name in names:
        if name in args:
            return args[args.index(name) + 1]
    return ""
received = __RECEIVED__
started = int(time.time() * 1000)
sessions = os.path.join(os.environ["HOME"], ".claude", "sessions")
os.makedirs(sessions, exist_ok=True)
entry = {"pid": os.getpid(), "sessionId": arg("--session-id", "--resume"), "cwd": os.getcwd(),
         "name": arg("--name", "-n"), "kind": "interactive", "status": "idle",
         "startedAt": started, "updatedAt": started}
with open(os.path.join(sessions, f"{os.getpid()}.json.tmp"), "w") as out:
    json.dump(entry, out)
os.replace(os.path.join(sessions, f"{os.getpid()}.json.tmp"), os.path.join(sessions, f"{os.getpid()}.json"))
inbox = os.environ["WT_CLAUDE_INBOX"]
for part in ("new", "cur", "tmp"):
    os.makedirs(os.path.join(inbox, part), exist_ok=True)
checked_in = 0
while True:
    if time.time() - checked_in >= 2:
        with open(os.path.join(inbox, "ready"), "w") as ready:
            ready.write('{"protocol":1}')
        checked_in = time.time()
    for name in sorted(os.listdir(os.path.join(inbox, "new"))):
        cur = os.path.join(inbox, "cur", name)
        try:
            os.rename(os.path.join(inbox, "new", name), cur)
        except OSError:
            continue
        with open(cur) as message:
            body = json.load(message)
        if "text" in body:
            with open(received, "a") as log:
                log.write(json.dumps(body["text"]) + "\n")
        with open(os.path.join(inbox, "cur", name[:-len(".json")] + ".result"), "w") as result:
            result.write('{"submitted":true}')
    time.sleep(0.05)
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--launcher", type=Path, help="wt-launcher; default: beside --binary")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--part", choices=("boards", "update", "late-wake"), required=True)
    args = parser.parse_args()
    root = args.output.resolve()
    binary = str(args.binary.resolve())
    launcher_source = (args.launcher or args.binary.with_name("wt-launcher")).resolve()
    spec = importlib.util.spec_from_file_location("wt_perf", Path(__file__).with_name("perf-baseline.py"))
    fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixture)
    main_clone, home, config = fixture.fixture(root, 2)
    tools = {str(Path(found).parent) for found in map(shutil.which, ("git", "tmux", "ps", "lsof")) if found}
    # Short, so tmux's socket path fits a socket address wherever --output
    # is; under a long output directory tmux cannot start at all.
    tmux_tmp = Path(tempfile.mkdtemp(prefix="wtns-", dir="/tmp"))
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

    def service_pids(clone=None):
        """`wt service run` processes of this fixture (this binary, or an
        installed copy of it after an update), their working directory the
        fixture's main clone. A child the service has forked but not yet
        exec'd (Linux lists it with the service's command line and working
        directory while it spawns git or tmux) is not a second service."""
        clone = clone or main_clone
        listed = subprocess.run(["ps", "-Ao", "pid=,ppid=,command="], capture_output=True, text=True).stdout
        parents = {}
        for line in listed.splitlines():
            fields = line.split(None, 2)
            if len(fields) == 3 and (
                    re.search(r" service run( --manager \w+)?$", fields[2]) and str(root) in fields[2]
                    or fields[2] == f"{binary} service run"):
                parents[int(fields[0])] = int(fields[1])
        pids = [pid for pid, parent in parents.items() if parent not in parents]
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
            if cwd in (str(clone), str(clone.resolve())):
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

    def titles_by_slug():
        with sqlite3.connect(f"file:{root / 'state/wt.sqlite'}?mode=ro", uri=True) as state:
            records = [json.loads(row[0]) for row in state.execute("SELECT data FROM repository_state")]
        return {slug: data.get("manualTitle") for record in records
                for slug, data in record.get("slugs", {}).items()}

    def stored_titles():
        return set(titles_by_slug().values())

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

    def boards_part():
        # 1. A board starts the service itself; a second one shares it.
        a = board("a")
        a.settled()
        first = one_service()
        # Started through an intermediate, so no board is left to reap it.
        parent = int(subprocess.run(["ps", "-o", "ppid=", "-p", str(first)], capture_output=True,
                                    text=True).stdout.strip())
        assert parent != a.pid, "the service is the board's child"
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
        before = status()["started_at_ms"]
        began = time.monotonic()
        c = board("c")
        c.settled()
        # In place: the same process runs again on the new configuration.
        reconfigured = one_service()
        assert reconfigured == revived, "a configuration restart did not run in place"
        s = attached(2)
        assert s["config_matches"] is True and s["started_at_ms"] != before, s
        result["config_restart_in_place_to_reconnected_ms"] = round((time.monotonic() - began) * 1000)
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
        hung.kill()
        hung.wait()
        (holder_dir / "state.json").unlink()
        # 12. A board that cannot start the service runs in-process and
        # holds the service lock while it runs, so nothing starts a
        # service beside its engine.
        service_log = Path(status()["log"])
        service_log.unlink(missing_ok=True)
        service_log.mkdir()
        h = board("h")
        h.settled()
        s = status()
        assert s["in_process_board"] is True and s["pid"] == h.pid, s
        service_log.rmdir()
        refused = wt("service", "start", extra={"WT_SERVICE_START_WAIT_MS": "3000"}, check=False)
        assert refused.returncode != 0 and "in-process" in refused.stdout + refused.stderr, refused
        assert service_pids() == [], "a service started beside an in-process board"
        assert h.quit() == 0
        s = status()
        assert s["running"] is False and s["in_process_board"] is False, s
        # 13. The GitHub events listener runs inside the service.
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        secret = "native-service-events-secret"
        with config.open("a") as edited:
            edited.write(f'[github.events]\nhost = "127.0.0.1"\nport = {port}\nsecret = "{secret}"\n')
        wt("service", "start")
        hosting = one_service()
        wait(lambda: f"hosted by the wt service (pid {hosting})" in wt("events", "status").stdout, 15,
             "events status names the service as the listener's host")
        base = f"http://127.0.0.1:{port}"
        ping = b'{"zen":"fixture"}'
        assert deliver(base, ping, secret, signed=False) == 401
        assert deliver(base, ping, secret) == 200
        # The sealed fixture cannot reach GitHub, so the listener writes its
        # state but not the GitHub snapshot (github.json).
        listener = json.loads((root / "cache/events/state.json").read_text())
        assert listener["pid"] == hosting and listener["port"] == port, listener
        assert hosting in service_pids()
        wt("events", "restart")
        assert one_service() == hosting, "events restart did not restart the service in place"
        wait(lambda: deliver(base, ping, secret) == 200, 15, "the listener came back after the restart")
        # 13b. A stop sent while the service restarts in place is not lost:
        # the lock crosses the exec, so the stop waits for the successor
        # and stops it, and no service is left running.
        restarting_pid = one_service()
        hosting_started = status()["started_at_ms"]
        restarter = subprocess.Popen([binary, "events", "restart"], env=env, cwd=main_clone,
                                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        helpers.append(restarter)
        seen = wait(lambda: (lambda s: ("stopping" if s.get("stopping") else "restarting" if s.get("restarting")
                                        else "starting" if s.get("starting")
                                        else "restarted" if s.get("started_at_ms") != hosting_started
                                        else None))(status())
                    or (restarter.poll() is not None and "restarted"),
                    15, "the restart began")
        # Which phase the stop met; anything but "restarted" is the gap.
        result["stop_after_restart_met"] = seen
        stopped = wt("service", "stop", timeout=120, check=False)
        restarter.communicate(timeout=120)
        assert stopped.returncode == 0, stopped
        wait(lambda: restarting_pid not in service_pids(), 15, "the stop after a restart ended the service")
        time.sleep(1)
        assert service_pids() == [] and status()["running"] is False, (service_pids(), status())
        # 13c. Starts racing each other all succeed, with one service: the
        # later ones wait for the one that is starting instead of calling it
        # hung.
        racers = [subprocess.Popen([binary, "service", "start"], env=env, cwd=main_clone,
                                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                  for _ in range(4)]
        helpers.extend(racers)
        outcomes = [(racer.wait(timeout=120), racer.stdout.read()) for racer in racers]
        assert all(code == 0 for code, _ in outcomes), outcomes
        # A racer's own spawn that lost the lock leaves within half a second.
        wait(lambda: len(service_pids()) == 1, 10, "the racers' extra services left")
        result["racing_starts"] = [text.strip().splitlines()[-1:] for _, text in outcomes]
        wt("service", "stop")
        return ["auto-start", "shared", "keep_running", "restart+reconnect", "kill -9 restart",
                "config restart", "stop/start", "status/logs", "linger exit", "concurrent start",
                "state dir self-check", "hung lock holder", "in-process board holds the lock",
                "events listener in the service", "stop during a restart is not lost", "racing service starts"]

    def update_part():
        # 1. An update: the newly installed launcher's "service reconcile"
        # restarts the service in place onto the new build, and a board on
        # the old build relaunches onto it, keeping its row.
        install = home / ".local/share/wt"
        version_line = subprocess.run([binary, "--version"], env=env, capture_output=True, text=True,
                                      check=True).stdout.strip()
        old_build, target = version_line.split("(", 1)[1].rstrip(")").split(", ")
        new_build = old_build[:-1] + ("x" if old_build[-1] != "x" else "y")
        builds = {}
        for release, build in (("v0.0.1", old_build), ("v0.0.2", new_build)):
            version = {"releaseVersion": release, "buildId": build, "target": target}
            path = install / "versions" / f"{release}-{build}-{target}" / "bin" / "wt"
            path.parent.mkdir(parents=True)
            data = Path(binary).read_bytes()
            if build != old_build:
                # A second build to update to: the build id is compiled in.
                assert data.count(old_build.encode()) >= 1
                data = data.replace(old_build.encode(), build.encode())
            path.write_bytes(data)
            path.chmod(0o755)
            if build != old_build and sys.platform == "darwin":
                subprocess.run(["codesign", "-f", "-s", "-", str(path)], check=True, capture_output=True)
            builds[build] = (version, path)
        (install / "bin").mkdir()
        launcher = install / "bin" / "wt"
        shutil.copy2(launcher_source, launcher)

        def install_current(build):
            version = builds[build][0]
            state = {"formatVersion": 1, "channel": "stable", "current": version, "lastGood": version,
                     "pendingBoot": None, "declinedBuildId": None, "lastCheckUnix": None, "history": []}
            (install / "state.json").write_text(json.dumps(state))

        def runs(pid):
            return subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True,
                                  text=True).stdout.strip()

        def reconcile():
            done = subprocess.run([str(launcher), "service", "reconcile"], env=env, cwd=main_clone,
                                  capture_output=True, text=True, timeout=120)
            assert done.returncode == 0, done
            return done.stdout

        install_current(old_build)
        u = Board(str(launcher), env, main_clone, "u")
        boards.append(u)
        u.settled()
        installed_service = one_service()
        assert str(builds[old_build][1]) in runs(installed_service), runs(installed_service)
        u.key(b"j")
        title_lands(u, "Picked")
        picked = next(slug for slug, title in titles_by_slug().items() if title == "Picked")
        install_current(new_build)
        began = time.monotonic()
        said = reconcile()
        result["reconcile_restart_ms"] = round((time.monotonic() - began) * 1000)
        assert f"in place: build {old_build} -> {new_build}" in said, said
        assert one_service() == installed_service, "the update did not restart the service in place"
        assert str(builds[new_build][1]) in runs(installed_service), runs(installed_service)
        assert status()["build"] == new_build
        wait(lambda: str(builds[new_build][1]) in runs(u.pid), 20, "the board relaunched onto the new build")
        attached(1)
        result["update_to_relaunched_board_ms"] = round((time.monotonic() - began) * 1000)
        u.settled()
        title_lands(u, "Relaunched")
        assert titles_by_slug()[picked] == "Relaunched", titles_by_slug()
        assert reconcile() == "", "reconcile spoke with the service already current"
        # With a layer open the board waits for it to close.
        u.key(b"?")
        time.sleep(0.5)
        install_current(old_build)
        assert "in place" in reconcile()
        attached(0)
        time.sleep(2)
        assert str(builds[new_build][1]) in runs(u.pid), "the board relaunched under an open layer"
        u.key(b"\x1b")
        wait(lambda: str(builds[old_build][1]) in runs(u.pid), 20, "the board relaunched once its layer closed")
        attached(1)
        u.settled()
        assert u.quit() == 0
        wt("service", "stop")
        # 2. A login unit (macOS: a launchd agent, here a fake launchctl
        # that supervises the job as launchd would). Install replaces a
        # service a board started; boards and the CLI then go through the
        # manager and never spawn one; the service reads the login shell's
        # environment, falling back to a minimal one when the shell hangs.
        if sys.platform == "darwin":
            launchd = root / "launchd"
            launchd.mkdir()
            fake = root / "fixture-bin" / "launchctl"
            fake.write_text(f"#!{sys.executable}\n"
                            + FAKE_LAUNCHCTL.replace("__STATE__", repr(str(launchd))))
            fake.chmod(0o755)
            login_path = root / "login-path"
            login_path.mkdir()
            exported = {name: env[name] for name in ("WT_TMUX_SOCKET", "TMUX_TMPDIR", "WT_UPDATE", "WT_SKILLS",
                                                     "WT_GITHUB", "WT_AUTOMATIONS", "WT_SERVICE", "LANG")}
            exported["PATH"] = os.pathsep.join([str(login_path), env["PATH"]])
            login_shell = root / "login-shell"
            login_shell.write_text(
                "#!/bin/sh\necho 'fixture rc: welcome'\necho 'fixture rc: stderr noise' >&2\n"
                + "".join(f"export {name}='{value}'\n" for name, value in exported.items())
                + "export TERM=xterm-login TMUX=/tmp/not-wt,1,1 SHLVL=7 FIXTURE_LOGIN=yes\n"
                + 'while [ "$#" -gt 0 ]; do [ "$1" = -c ] && { shift; exec /bin/sh -c "$1"; }; shift; done\n')
            login_shell.chmod(0o755)
            hanging_shell = root / "hanging-shell"
            hanging_shell.write_text("#!/bin/sh\necho 'fixture rc: thinking'\nexec sleep 6007\n")
            hanging_shell.chmod(0o755)
            (launchd / "shell").write_text(str(login_shell))

            def calls():
                path = launchd / "calls.log"
                return path.read_text().splitlines() if path.exists() else []

            def managed_pid():
                path = next(launchd.glob("*.pid"), None)
                return int(path.read_text()) if path else None

            def service_log():
                return (service_dir() / "service.log").read_text(errors="replace")

            wt("service", "start")
            spawned = one_service()
            began = time.monotonic()
            said = wt("service", "install").stdout
            result["install_ms"] = round((time.monotonic() - began) * 1000)
            plists = list((home / "Library/LaunchAgents").glob("com.wt.host.*.plist"))
            assert len(plists) == 1, plists
            plist = plists[0]
            assert plist.stem == "com.wt.host." + service_dir().name, plist
            result["plist"] = plist.read_text()
            assert "starts the wt service at login" in said, said
            assert spawned not in service_pids(), "install left the spawned service running"
            run_by_launchd = one_service()
            assert run_by_launchd == managed_pid(), (run_by_launchd, managed_pid())
            assert "--manager launchd" in runs(run_by_launchd)
            s = status()
            assert s["manager"] == "launchd" and s["unit"] == str(plist), s
            assert s["environment"] == "login shell", s
            assert f"PATH={login_path}" in service_log(), service_log()[-800:]
            assert "already current" not in said
            assert "installed and current" in wt("service", "install").stdout
            bootstraps = sum(1 for call in calls() if call.startswith("bootstrap"))
            assert "starts the wt service at login" in wt("service", "install", "--force").stdout
            assert sum(1 for call in calls() if call.startswith("bootstrap")) == bootstraps + 1, calls()
            # A board connects to it; after a crash launchd starts it again
            # and the board reconnects, starting nothing itself.
            # With no tmux server running, the board starts wt's own, so its
            # sessions take the terminal's context rather than the service's.
            tmux = ["tmux", "-L", env["WT_TMUX_SOCKET"]]
            subprocess.run([*tmux, "kill-server"], env=env, capture_output=True)
            m = board("m")
            m.settled()
            attached(1)
            wait(lambda: subprocess.run([*tmux, "show-options", "-gv", "exit-empty"], env=env, capture_output=True,
                                        text=True).stdout.strip() == "off", 10,
                 "the board started wt's tmux server for the managed service")
            crashed = one_service()
            os.kill(crashed, signal.SIGKILL)
            wait(lambda: managed_pid() not in (None, crashed), 20, "launchd restarted the crashed service")
            attached(1)
            assert one_service() == managed_pid()
            title_lands(m, "Managed")
            # stop goes through the manager and stays stopped.
            said = wt("service", "stop").stdout
            assert "until the next login" in said, said
            assert any(call.startswith("bootout") for call in calls())
            m.wait_for(lambda text: b"wt service start" in text, 10, "the board never said the service was stopped")
            time.sleep(1.5)
            assert service_pids() == [], "something started the stopped managed service"
            # start, then restart, go through the manager too.
            wt("service", "start")
            attached(1)
            assert one_service() == managed_pid()
            before = one_service()
            asked = len(calls())
            said = wt("service", "restart").stdout
            assert "restarted by launchd" in said, said
            # bootout lets the service drain; kickstart -k would kill it.
            assert [call.split()[0] for call in calls()[asked:] if not call.startswith("print")] == \
                ["bootout", "bootstrap"], calls()[asked:]
            assert one_service() == managed_pid() != before
            attached(1)
            assert m.quit() == 0
            # A starting board asks launchd instead of spawning.
            wt("service", "stop")
            asked = len(calls())
            n = board("n")
            n.settled()
            assert any(call.startswith("bootstrap") for call in calls()[asked:]), calls()[asked:]
            assert one_service() == managed_pid()
            assert n.quit() == 0
            # A login shell that hangs: the service starts with a minimal
            # environment, with the launcher's directory on PATH, and serves.
            (launchd / "shell").write_text(str(hanging_shell))
            began = time.monotonic()
            wt("service", "restart")
            result["hanging_shell_restart_ms"] = round((time.monotonic() - began) * 1000)
            s = status()
            assert s["answering"] and s["environment"].startswith("minimal (capture failed"), s
            result["minimal_environment"] = s["environment"]
            assert f"PATH={install / 'bin'}:" in service_log(), service_log()[-800:]
            assert not [pid for pid in subprocess.run(["pgrep", "-f", "sleep 6007"], capture_output=True,
                                                     text=True).stdout.split()], "the hanging shell was left running"
            (launchd / "shell").write_text(str(login_shell))
            # uninstall: unloaded, removed, stopped; the next start spawns.
            said = wt("service", "uninstall").stdout
            assert "the wt service stopped" in said and "wt service start" in said, said
            assert not plist.exists() and service_pids() == []
            assert not list(launchd.glob("*.json")), "launchd still lists the unit"
            wt("service", "start")
            assert status()["manager"] == "none" and managed_pid() is None
            wt("service", "stop")
        return ["update reconcile in place", "board relaunch keeps its row", "relaunch waits for a layer",
                *(["launchd install", "manager start/stop/restart", "manager crash restart",
                   "board asks the manager", "login-shell environment", "hanging shell falls back",
                   "uninstall"] if sys.platform == "darwin" else [])]

    def late_wake_part():
        # A wake whose time passes while the service is stopped arrives
        # late and says so, the gap raises one notice (attention feed and
        # [notify] command), and [service] keep_awake holds one idle-sleep
        # assertion that an in-place restart does not double.
        received = root / "claude-received.jsonl"
        fake_claude = root / "fixture-bin" / "claude"
        fake_claude.write_text(f"#!{sys.executable}\n" + FAKE_CLAUDE.replace("__RECEIVED__", repr(str(received))))
        fake_claude.chmod(0o755)
        told = root / "notified.jsonl"
        notifier = root / "notify.py"
        notifier.write_text("import json, sys\n"
                            f"open({str(told)!r}, 'a').write(json.dumps(sys.argv[1:]) + '\\n')\n")
        with config.open("a") as edited:
            edited.write('[service]\nkeep_awake = "1h"\n'
                         f'[notify]\ncommand = [{json.dumps(sys.executable)}, {json.dumps(str(notifier))}, "{{{{title}}}}", "{{{{body}}}}"]\n')
        late_env = {"WT_AUTOMATIONS": "on", "WT_WAKE_LATE_GRACE_MS": "1000", "WT_MISSED_WAKE_GAP_MS": "4000"}
        wt("service", "start", extra=late_env)
        engine = one_service()
        bench = expect.worktree_names(binary, env, main_clone)["bench-000"]
        said = wt("wake", "25s", "--slug", "bench-000", "-m", "native late wake", extra=late_env).stdout
        assert expect.wakes(bench) in said, said
        due = time.monotonic() + 25

        def sleep_holds(pid):
            listed = subprocess.run(["ps", "-Ao", "pid=,ppid=,command="], capture_output=True, text=True).stdout
            return [line for line in listed.splitlines()
                    if len(line.split(None, 2)) == 3 and line.split(None, 2)[1] == str(pid)
                    and re.match(r"(/usr/bin/)?caffeinate -i -w \d+$", line.split(None, 2)[2])]

        wait(lambda: len(sleep_holds(engine)) == 1, 15, "keep_awake started one idle-sleep assertion")
        wt("events", "restart", extra=late_env)
        assert one_service() == engine, "events restart did not restart in place"
        wait(lambda: len(sleep_holds(engine)) == 1, 15, "the restarted engine holds one assertion")
        time.sleep(2)
        assert len(sleep_holds(engine)) == 1, sleep_holds(engine)
        result["keep_awake_after_restart"] = sleep_holds(engine)
        assert time.monotonic() < due - 2, "the wake came due before the service could be stopped"
        wt("service", "stop")
        assert not sleep_holds(engine), "the idle-sleep assertion outlived the service"
        assert not received.exists(), "the wake was delivered before it was due"
        time.sleep(max(0.0, due - time.monotonic()) + 7)
        wt("service", "start", extra=late_env)
        prompts = wait(lambda: received.exists() and received.read_text().splitlines(), 60,
                       "the late wake reached the fake Claude session")
        prompt = json.loads(prompts[0])
        result["late_wake_prompt"] = prompt
        assert expect.LATE_WAKE_PROMPT.match(prompt), prompt
        assert prompt.endswith("native late wake"), prompt
        notices = wait(lambda: told.exists() and told.read_text().splitlines(), 20,
                       "the missed wake-ups notice reached [notify] command")
        notice = json.loads(notices[0])
        result["missed_notice"] = notice
        assert notice[0] == "wt · missed wake-ups", notice
        assert notice[1].startswith("1 timed watch came due while nothing was evaluating watches"), notice
        assert expect.missed_wake(bench) in notice[1], notice

        def attention_lines():
            found = 0
            for log in root.rglob("*.log"):
                for line in log.read_text(errors="replace").splitlines():
                    if "wt_attention" in line and "came due while nothing was evaluating" in line:
                        found += 1
            return found

        wait(attention_lines, 10, "the attention feed has the missed wake-ups notice")
        # Started again soon after: no gap, no second notice.
        wt("service", "stop")
        wt("service", "start", extra=late_env)
        attached(0)
        time.sleep(4)
        assert len(told.read_text().splitlines()) == 1, told.read_text()
        assert len(received.read_text().splitlines()) == 1, received.read_text()
        wt("service", "stop")
        return ["late wake says so", "missed wake-ups notice once", "keep_awake one assertion across restart"]

    try:
        covered = {"boards": boards_part, "update": update_part, "late-wake": late_wake_part}[args.part]()
        result.update(ok=True, part=args.part, runtime_s=round(time.monotonic() - started, 1), covered=covered)
        (root / "result.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps(result))
    finally:
        for launched in boards:
            launched.close()
            (root / f"board-{launched.name}.txt").write_bytes(launched.text())
        for helper in helpers:
            helper.kill()
            helper.wait()
        # The fake launchd's supervisors first, or they start the service
        # again.
        for record in (root / "launchd").glob("*.json"):
            try:
                os.kill(json.loads(record.read_text())["supervisor"], signal.SIGTERM)
            except (OSError, ValueError, KeyError):
                pass
        wait(lambda: not list((root / "launchd").glob("*.pid")), 80, "fake launchd supervisors stopped")
        for pid in service_pids():
            os.kill(pid, signal.SIGTERM)
        wait(lambda: not service_pids(), 20, "fixture services stopped")
        subprocess.run(["tmux", "-L", env["WT_TMUX_SOCKET"], "kill-server"], env=env, capture_output=True)
        shutil.rmtree(tmux_tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
