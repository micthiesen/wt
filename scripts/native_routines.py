"""A sealed wt whose clock, GitHub and agents a check controls, for routines.

- The clock: a dylib shifts the wall clock of the processes that load it, by
  an offset read from a file on every call, so a running service sees the time
  jump. The machine's clock is never touched, and time a process measures (its
  timers) runs on as it does.
- GitHub: `fake_gh.py` as `gh`.
- Agents: a stub `claude` that registers as Claude Code does, takes its first
  prompt from wt's inbox and then does what the check planned for its routine.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time

from fake_gh import Hub
from native_service import recorded_pids, stop_services

SCRIPTS = Path(__file__).resolve().parent

CLOCK = r'''
#include <fcntl.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
static volatile long long *shift_ms(void) {
    static volatile long long *shift;
    static long long none;
    if (!shift) {
        const char *path = getenv("FAKE_CLOCK");
        int fd = path ? open(path, O_RDONLY | O_CLOEXEC) : -1;
        void *at = fd < 0 ? MAP_FAILED : mmap(0, 8, PROT_READ, MAP_SHARED, fd, 0);
        if (fd >= 0) close(fd);
        shift = at == MAP_FAILED ? &none : at;
    }
    return shift;
}
static int gettime(clockid_t clock, struct timespec *at) {
    int failed = clock_gettime(clock, at);
    if (!failed && clock == CLOCK_REALTIME) {
        long long now = at->tv_sec * 1000000000LL + at->tv_nsec + *shift_ms() * 1000000LL;
        at->tv_sec = now / 1000000000LL;
        at->tv_nsec = now % 1000000000LL;
    }
    return failed;
}
static int timeofday(struct timeval *at, void *zone) {
    struct timespec now;
    if (gettime(CLOCK_REALTIME, &now)) return -1;
    at->tv_sec = now.tv_sec;
    at->tv_usec = (int)(now.tv_nsec / 1000);
    return 0;
}
static time_t seconds(time_t *at) {
    struct timespec now;
    gettime(CLOCK_REALTIME, &now);
    if (at) *at = now.tv_sec;
    return now.tv_sec;
}
#define SWAP(ours, theirs) \
    __attribute__((used, section("__DATA,__interpose"))) static struct { const void *a, *b; } swap_##ours = \
        {(const void *)ours, (const void *)theirs}
SWAP(gettime, clock_gettime);
SWAP(timeofday, gettimeofday);
SWAP(seconds, time);
'''

# What an agent does is the plan of its routine, `<home>/plans/<routine>.json`,
# a list of steps; `*` is any routine without one.
AGENT = r'''
import json, os, re, subprocess, sys, time
from pathlib import Path

if sys.argv[1:] == ["--version"]:
    print("2.1.400 (Claude Code)")
    sys.exit(0)

def arg(*names):
    return next((sys.argv[sys.argv.index(name) + 1] for name in names if name in sys.argv), "")

home, slug = Path(os.environ["HOME"]), os.environ.get("WT_AGENT", "")
sessions, me = home / ".claude" / "sessions", f"{os.getpid()}.json"
sessions.mkdir(parents=True, exist_ok=True)
conversation = arg("--session-id", "--resume")
transcript = home / ".claude" / "projects" / re.sub(r"[^A-Za-z0-9]", "-", os.getcwd()) / f"{conversation}.jsonl"
transcript.parent.mkdir(parents=True, exist_ok=True)
def status(word):
    now = int(time.time() * 1000)
    (sessions / f"{me}.tmp").write_text(json.dumps({
        "pid": os.getpid(), "sessionId": conversation, "cwd": os.getcwd(),
        "name": arg("--name", "-n"), "kind": "interactive", "status": word, "startedAt": now, "updatedAt": now}))
    (sessions / f"{me}.tmp").replace(sessions / me)
status("idle")

def log(what, **more):
    with open(home / "agents.jsonl", "a") as out:
        out.write(json.dumps({"slug": slug, "pid": os.getpid(), "what": what, **more}) + "\n")

inbox = Path(os.environ["WT_CLAUDE_INBOX"])
for part in ("new", "cur", "tmp"):
    (inbox / part).mkdir(parents=True, exist_ok=True)

checked_in = 0
def prompts():
    global checked_in
    if abs(time.time() - checked_in) >= 1:
        checked_in = time.time()
        (inbox / "tmp" / "ready").write_text('{"protocol":1}')
        os.utime(inbox / "tmp" / "ready", (checked_in,) * 2)  # the kernel stamps files with the machine's clock
        (inbox / "tmp" / "ready").replace(inbox / "ready")
    for name in sorted(os.listdir(inbox / "new")):
        (inbox / "new" / name).rename(inbox / "cur" / name)
        body = json.loads((inbox / "cur" / name).read_text())
        (inbox / "cur" / f"{name.removesuffix('.json')}.result").write_text('{"submitted":true}')
        if "text" in body or "command" in body:
            text = body.get("text") or f"/{body['command']} {body['args']}".strip()
            said = f"<command-name>{text}</command-name>" if text.startswith("/") else text
            with open(transcript, "a") as out:
                out.write(json.dumps({"type": "user", "message": {"role": "user", "content": said},
                                      "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.999Z", time.gmtime())}) + "\n")
            yield text

def sh(*argv):
    clock = {"DYLD_INSERT_LIBRARIES": os.environ["FAKE_CLOCK_LIB"]} if argv[0] == "wt" else {}
    done = subprocess.run(argv, capture_output=True, text=True, env={**os.environ, **clock})
    log("ran", argv=argv, code=done.returncode, said=(done.stdout + done.stderr)[-400:])
    return done.returncode

def act(step):
    word, *rest = step
    if word == "sleep":
        time.sleep(rest[0])
    elif word == "wait":  # until a file of that name exists in the home
        while not (home / rest[0]).exists():
            time.sleep(0.05)
    elif word == "commit":
        path = Path(rest[0] if rest else f"{slug}.md")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"{slug}\n")
        sh("git", "add", str(path))
        sh("git", "commit", "-qm", f"Work of {slug}")
        sh("git", "push", "-q", "origin", "HEAD")
    elif word == "merge":  # as the babysit skill does: 75 is "try again later"
        while sh("wt", "merge") == 75:
            time.sleep(0.5)
    else:
        sh(*step)

def work():
    brief = Path("prompt.txt")
    text = brief.read_text() if brief.exists() else ""
    brief.unlink(missing_ok=True)
    routine = re.search(r"# Routine `([^`]+)`", text)
    log("began", brief=text)
    plans = [home / "plans" / f"{routine.group(1) if routine else '*'}.json", home / "plans" / "*.json"]
    for step in json.loads(next(plan for plan in plans if plan.exists()).read_text()):
        act(step)
    log("finished")

while True:
    for text in prompts():
        log("told", text=text)
        if text.startswith("/start"):
            status("busy")
            work()
            status("idle")
    time.sleep(0.05)
'''

NOTHING = [["wt", "status", "dropped", "-m", "Nothing to do: looked everywhere"]]
READY = ["wt", "status", "ready", "--risk", "low", "-m",
         "Adds a file.\nREVERT: safe\nIF WRONG: nobody sees it, a file is there"]
PULL_REQUEST = [["commit"], ["gh", "pr", "create"], READY]
MERGED = [*PULL_REQUEST, ["wt", "babysit"], ["merge"]]


def when(text: str, zone: str = "UTC") -> int:
    """A local wall time, `2027-01-04 08:59:58`, in epoch milliseconds."""
    from datetime import datetime
    from zoneinfo import ZoneInfo
    return int(datetime.fromisoformat(text).replace(tzinfo=ZoneInfo(zone)).timestamp() * 1000)


class Rig:
    def __init__(self, binary: Path, start: str, zone: str = "UTC"):
        self.binary, self.zone = Path(binary).resolve(), zone
        self.root = root = Path(tempfile.mkdtemp(prefix="wt-routines-", dir="/tmp")).resolve()
        self.home, self.repo, self.origin = root / "home", root / "repo", root / "origin.git"
        self.bin, self.state, self.worktrees = root / "bin", root / "state", root / "worktrees"
        for directory in (self.home / "plans", self.home / ".claude", self.bin, self.state, self.worktrees):
            directory.mkdir(parents=True)
        git = lambda *args, cwd=root: subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, timeout=20)
        (self.home / ".claude" / "CLAUDE.md").write_text("fixture\n")  # skills go only where Claude Code is used
        (self.home / ".gitconfig").write_text(
            "[user]\nname = Fixture\nemail = fixture@example.invalid\n[init]\ndefaultBranch = main\n")
        git("init", "-q", "--bare", "-b", "main", str(self.origin))
        git("clone", "-q", str(self.origin), str(self.repo))
        for key, value in (("user.name", "Fixture"), ("user.email", "fixture@example.invalid")):
            git("config", key, value, cwd=self.repo)
        (self.repo / "README.md").write_text("fixture\n")
        git("checkout", "-q", "-B", "main", cwd=self.repo)
        git("add", ".", cwd=self.repo)
        git("commit", "-qm", "First", cwd=self.repo)
        git("push", "-q", "-u", "origin", "main", cwd=self.repo)

        (root / "clock.c").write_text(CLOCK)
        self.clock_lib, self.clock = root / "clock.dylib", root / "clock"
        subprocess.run(["cc", "-dynamiclib", "-arch", "arm64", "-arch", "arm64e", "-O1", "-o", str(self.clock_lib), str(root / "clock.c")], check=True)
        self.clock.write_bytes(bytes(8))
        self.set_clock(start)

        self.github = Hub.create(root / "github.json", self.origin)
        self.script("gh", (SCRIPTS / "fake_gh.py").read_text())
        self.script("claude", f"#!{sys.executable}\n{AGENT}")
        self.script("osascript", f'#!/bin/sh\nfor last; do :; done\nprintf "%s\\n" "$last" >> "{self.home}/notices"\n')
        # Holds a git command whose arguments contain what <home>/hold says.
        self.script("git", f'''#!/bin/sh
if [ -e "{self.home}/hold" ]; then case "$*" in *"$(cat "{self.home}/hold")"*)
echo $$ >> "{self.home}/held"; while [ -e "{self.home}/hold" ]; do sleep 0.05; done;; esac; fi
exec {shutil.which("git")} "$@"
''')
        (self.bin / "wt").symlink_to(self.binary)
        self.config = root / "config.toml"
        self.env = {
            "HOME": str(self.home), "WT_CONFIG": str(self.config), "WT_REPO_CONFIG": str(self.config),
            "PATH": os.pathsep.join([str(self.bin), *dict.fromkeys(
                str(Path(shutil.which(tool)).parent) for tool in ("git", "tmux", "python3")), "/usr/bin", "/bin", "/usr/sbin", "/sbin"]),
            "SHELL": "/bin/sh", "TERM": "xterm-256color", "LANG": "en_US.UTF-8", "TZ": zone,
            "TMUX_TMPDIR": str(root), "WT_TMUX_SOCKET": "tmux", "WT_UPDATE": "off", "WT_SKILLS": "off",
            "FAKE_GH_STATE": str(self.github.path), "FAKE_CLOCK": str(self.clock), "FAKE_CLOCK_LIB": str(self.clock_lib),
            **{name: os.environ[name] for name in ("WT_NATIVE_CHECK", "WT_LOG") if name in os.environ},
        }

    def script(self, name: str, text: str) -> None:
        (self.bin / name).write_text(text)
        (self.bin / name).chmod(0o755)

    # The clock.

    def set_clock(self, to) -> None:
        to = when(to, self.zone) if isinstance(to, str) else to
        with open(self.clock, "r+b") as clock:
            clock.write((to - int(time.time() * 1000)).to_bytes(8, sys.byteorder, signed=True))

    def now(self) -> int:
        return int(time.time() * 1000) + int.from_bytes(self.clock.read_bytes(), sys.byteorder, signed=True)

    def skip(self, minutes: float) -> None:
        self.set_clock(self.now() + int(minutes * 60_000))

    # Git.

    def hold(self, command: str) -> None:
        """Stop the next git commands that contain `command` before they act."""
        (self.home / "held").unlink(missing_ok=True)
        (self.home / "hold").write_text(command)

    def held(self) -> bool:
        return (self.home / "held").exists()

    def release(self) -> None:
        (self.home / "hold").unlink(missing_ok=True)

    def branches(self) -> list[str]:
        refs = subprocess.run(["git", "for-each-ref", "--format=%(refname:short)", "refs/heads"], cwd=self.repo,
                              capture_output=True, text=True, check=True).stdout.split()
        return [ref for ref in refs if ref not in ("main", "nudge")]

    def trees(self) -> list[str]:
        return sorted(path.name for path in self.worktrees.iterdir() if path.name != "nudge")

    def reread(self) -> None:
        """Have the service read GitHub again, which it does when the branches
        of the worktrees change and otherwise every few minutes."""
        nudge = self.worktrees / "nudge"
        change = ["remove", str(nudge)] if nudge.exists() else ["add", "-q", "-B", "nudge", str(nudge)]
        subprocess.run(["git", "worktree", *change], cwd=self.repo, check=True, capture_output=True)

    # wt.

    def configure(self, *routines: str, more: str = "") -> None:
        """One `[[automations]]` table per routine: `id schedule` and any
        further keys after a `;`."""
        text = (f'[paths]\nmain_clone = "{self.repo}"\nworktree_root = "{self.worktrees}"\n'
                f'cache_db = "{self.root / "cache" / "query.sqlite"}"\nstate_db = "{self.state / "wt.sqlite"}"\n'
                f'[branch]\nprefix = "test"\nbase = "main"\n[skills]\nstartup_check = false\n{more}\n')
        for routine in routines:
            head, _, keys = routine.partition(";")
            name, _, schedule = head.strip().partition(" ")
            text += (f'[[automations]]\nid = "{name}"\non = "schedule"\nschedule = "{schedule.strip()}"\n'
                     f'prompt = "Do {name}."\n{keys.strip()}\n')
        self.config.write_text(text)

    def plan(self, routine: str, steps: list) -> None:
        (self.home / "plans" / f"{routine}.json").write_text(json.dumps(steps))

    def wt(self, *argv: str, ok: bool | None = True, timeout: float = 90) -> str:
        done = subprocess.run([str(self.binary), *argv], cwd=self.repo, text=True, capture_output=True, timeout=timeout,
                              env={**self.env, "DYLD_INSERT_LIBRARIES": str(self.clock_lib)})
        said = done.stdout + done.stderr
        assert ok is None or (done.returncode == 0) == ok, f"wt {argv}: {done.returncode}\n{said}"
        return said

    def start(self) -> int:
        if not (self.home / ".claude" / "skills" / "start").exists():
            self.wt("skills", "sync", "--yes")  # an agent is started with one
        self.wt("service", "start")
        return self.service()

    def service(self) -> int:
        [pid] = recorded_pids(self.home)
        return pid

    def kill_service(self) -> None:
        pid = self.service()
        os.kill(pid, signal.SIGKILL)
        wait_for("the service to be gone", lambda: not running(pid))

    def record(self, routine: str) -> dict:
        db = sqlite3.connect(f"file:{self.state / 'wt.sqlite'}?mode=ro", uri=True)
        try:
            rows = db.execute("select data from repository_state").fetchall()
        finally:
            db.close()
        return json.loads(rows[0][0]).get("routines", {}).get(routine, {}) if rows else {}

    def runs(self, routine: str) -> list[dict]:
        return self.record(routine).get("runs", [])

    def outcomes(self, routine: str) -> list[str]:
        return [run.get("outcome", "open") for run in self.runs(routine)]

    def adopted(self, *routines: str) -> None:
        wait_for("the routines to be adopted", lambda: all(self.record(one).get("schedule") for one in routines))

    def agents(self, what: str = "began") -> list[dict]:
        path = self.home / "agents.jsonl"
        lines = map(json.loads, path.read_text().splitlines()) if path.exists() else ()
        return [line for line in lines if line["what"] == what]

    def notices(self) -> list[str]:
        path = self.home / "notices"
        return path.read_text().splitlines() if path.exists() else []

    def log(self) -> str:
        """The end of wt's own log."""
        lines = [line for path in sorted((self.root / "cache" / "logs" / "app").glob("*.log"))
                 for line in path.read_text().splitlines()]
        return "\n".join(line[:400] for line in lines[-12:])

    def close(self) -> None:
        try:
            stop_services(self.binary, {**self.env, "DYLD_INSERT_LIBRARIES": str(self.clock_lib)}, self.repo, self.home)
        finally:
            subprocess.run(["tmux", "-L", "tmux", "kill-server"], env=self.env, capture_output=True, timeout=10)
            if not os.environ.get("KEEP_RIG"):
                shutil.rmtree(self.root, ignore_errors=True)

    def __enter__(self) -> "Rig":
        return self

    def __exit__(self, *failure) -> None:
        self.close()


def running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def wait_for(what: str, holds, seconds: float = 20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if found := holds():
            return found
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {what}")
