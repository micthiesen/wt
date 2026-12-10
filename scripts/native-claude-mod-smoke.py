#!/usr/bin/env python3
"""Deliver messages to a real Claude Code session through wt's mod.

Run by hand before a release that touches Claude delivery. Requires claude
(logged in), tmux, Python 3 and Cargo. wt's production launch and messenger
(crates/wt-harness/examples/claude-mod-smoke.rs) start one session on a
private tmux server, with a private wt cache and project directory, on the
cheapest model in the default permission mode. Claude Code keeps its own
login, registry and transcript under the real HOME, as it does for any
session. Every prompt is a trivial one-word reply.

Cases: a message to an idle session with a draft in its input box, a slash
command, a message to a busy session, a message after Esc, one with the
mod switched off (WT_INSPECT=off), and a steering message taken into a
running turn between its tool calls. The project allows `sleep` in Bash so
that turn has a tool call to wait on.
"""

from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import time

REPO = pathlib.Path(__file__).resolve().parent.parent
DRAFT = "draft words stay put"


def require(program: str) -> str:
    path = shutil.which(program)
    if not path:
        raise RuntimeError(f"{program} must be installed and available on PATH")
    return path


def run(argv: list[str], *, env: dict[str, str], timeout: int = 30) -> str:
    result = subprocess.run(argv, env=env, text=True, capture_output=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"{' '.join(argv[:3])}: {result.stderr.strip() or result.stdout.strip()}")
    return result.stdout


def wait_for(label: str, predicate, seconds: float, screen) -> None:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.2)
    raise RuntimeError(f"Timed out waiting for {label}:\n{screen()}")


def main() -> None:
    require("claude")
    require("tmux")
    cargo = require("cargo")
    subprocess.run([cargo, "build", "--quiet", "-p", "wt-harness", "--example", "claude-mod-smoke"], cwd=REPO, check=True)
    example = REPO / "target" / "debug" / "examples" / "claude-mod-smoke"
    home = pathlib.Path.home()
    scratch = pathlib.Path(tempfile.mkdtemp(prefix="wtcm-", dir="/tmp")).resolve()
    cache = scratch / "cache"
    cache.mkdir()
    cwd = scratch / "project"
    (cwd / ".claude" / "commands").mkdir(parents=True)
    (cwd / ".claude" / "commands" / "wtsmoke.md").write_text("Reply with only the word beta.\n")
    (cwd / ".claude" / "settings.json").write_text(json.dumps({"permissions": {"allow": ["Bash(sleep:*)"]}}))
    socket = scratch / "tmux.sock"
    env = {
        name: os.environ[name]
        for name in ("PATH", "USER", "LOGNAME", "LANG", "SHELL")
        if name in os.environ
    }
    env.update({"HOME": str(home), "TERM": "xterm-256color"})
    base = [str(home), str(cache), str(socket), str(cwd)]

    def step(name: str, *extra: str, environ: dict[str, str] | None = None, timeout: int = 150) -> str:
        return run([str(example), name, *base, *extra], env=environ or env, timeout=timeout).strip()

    def tmux(*args: str) -> str:
        return run(["tmux", "-S", str(socket), "-f", "/dev/null", *args], env=env)

    def screen() -> str:
        try:
            return tmux("capture-pane", "-p", "-t", "=smoke:")
        except Exception:
            return "<session unavailable>"

    session_id = ""

    def registry() -> dict:
        for path in (home / ".claude" / "sessions").glob("*.json"):
            try:
                entry = json.loads(path.read_text())
            except (OSError, json.JSONDecodeError):
                continue
            if entry.get("sessionId") == session_id:
                return entry
        return {}

    def idle() -> bool:
        return registry().get("status") == "idle"

    def records() -> list[dict]:
        path = pathlib.Path(step("transcript"))
        if not path.exists():
            return []
        out = []
        for line in path.read_text().splitlines():
            try:
                out.append(json.loads(line))
            except json.JSONDecodeError:
                pass
        return out

    def user_texts() -> list[str]:
        texts = []
        for record in records():
            if record.get("type") != "user":
                continue
            content = record.get("message", {}).get("content")
            if isinstance(content, str):
                texts.append(content)
        return texts

    def send(text: str, environ: dict[str, str] | None = None, how: str = "send") -> dict:
        outcome = json.loads(step(how, text, environ=environ))
        print(f"  {text!r} -> {json.dumps(outcome)}")
        return outcome

    def check(label: str, ok: bool, detail: object = "") -> None:
        if not ok:
            raise RuntimeError(f"FAIL {label}: {detail}\n{screen()}")
        print(f"PASS {label}")

    starter = None
    try:
        print(f"Installed Claude Code: {run(['claude', '--version'], env=env).strip()}")
        starter = subprocess.Popen([str(example), "start", *base], env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        output = starter.communicate(timeout=120)[0]
        if starter.returncode:
            raise RuntimeError(f"start failed: {output}\n{screen()}")
        session_id = output.split()[-1]
        inbox = cache / "inbox" / "smoke"
        # A new project directory asks for trust first, with "No, exit"
        # selected.
        deadline = time.monotonic() + 60
        while not (inbox / "ready").exists():
            if time.monotonic() > deadline:
                raise RuntimeError(f"Timed out waiting for wt's mod to check in:\n{screen()}")
            if "Yes, I trust this folder" in screen():
                tmux("send-keys", "-t", "=smoke:", "Down")
                time.sleep(0.3)
                tmux("send-keys", "-t", "=smoke:", "Enter")
                time.sleep(2)
            time.sleep(0.3)
        wait_for("an idle session", idle, 60, screen)
        check("the session loaded wt's mod and its inbox is private", oct((inbox).stat().st_mode & 0o777) == "0o700")

        print("Case 1: idle session with a draft")
        tmux("send-keys", "-t", "=smoke:", "-l", DRAFT)
        wait_for("the draft on screen", lambda: DRAFT in screen(), 10, screen)
        hooks_before = json.loads(step("hooks")) or {}
        started = time.time() * 1000
        text = "Reply with only the word alpha."
        outcome = send(text)
        check("sent by wt's mod and confirmed", outcome.get("transport") == "Mod" and outcome.get("delivered") is True, outcome)
        check("recorded as a bare user turn, no paste tag", text in user_texts() and not any("pasted_content" in t and "alpha" in t for t in user_texts()), user_texts()[-3:])
        wait_for("the turn to end", idle, 90, screen)
        check("the draft survived", DRAFT in screen())
        hooks_after = json.loads(step("hooks")) or {}
        check(
            "the UserPromptSubmit hook recorded the mod's prompt",
            hooks_after.get("seq", 0) > hooks_before.get("seq", 0) and (hooks_after.get("turnSince") or hooks_after.get("at", 0)) >= started,
            hooks_after,
        )
        tmux("send-keys", "-t", "=smoke:", *(["BSpace"] * len(DRAFT)))
        wait_for("the draft cleared", lambda: DRAFT not in screen(), 10, screen)

        print("Case 2: slash command")
        outcome = send("/wtsmoke")
        check("the command ran through wt's mod", outcome.get("transport") == "Mod" and outcome.get("delivered") is True, outcome)
        wait_for("the turn to end", idle, 90, screen)

        print("Case 3: busy session")
        outcome = send("Count from 1 to 80, one number per line, then say done.")
        check("the long prompt went through wt's mod", outcome.get("transport") == "Mod", outcome)
        busy_at_send = registry().get("status")
        outcome = send("Reply with only the word gamma.")
        check(f"queued behind the running turn (status {busy_at_send}) and confirmed", outcome.get("transport") == "Mod" and outcome.get("delivered") is True, outcome)
        wait_for("the queued prompt to run", lambda: "Reply with only the word gamma." in user_texts(), 120, screen)
        wait_for("the turn to end", idle, 120, screen)
        check("the queued prompt ran as its own turn", True)

        print("Case 4: after Esc")
        send("Count from 1 to 200, one number per line.")
        time.sleep(1.5)
        tmux("send-keys", "-t", "=smoke:", "Escape")
        wait_for("the stopped session to be idle", idle, 30, screen)
        outcome = send("Reply with only the word delta.")
        skip = outcome.get("mod_skip") or {}
        check(
            "the mod's drop moved it to the terminal, which delivered it",
            outcome.get("transport") == "Terminal" and skip.get("kind") == "Dropped" and outcome.get("delivered") is True,
            outcome,
        )
        wait_for("the turn to end", idle, 90, screen)

        print("Case 5: mod switched off")
        outcome = send("Reply with only the word epsilon.", environ={**env, "WT_INSPECT": "off"})
        skip = outcome.get("mod_skip") or {}
        check(
            "WT_INSPECT=off typed it into the terminal",
            outcome.get("transport") == "Terminal" and skip.get("kind") == "Disabled" and outcome.get("delivered") is True,
            outcome,
        )
        wait_for("the turn to end", idle, 90, screen)

        print("Case 6: steering into a running turn")
        start = len(records())
        send("Use the Bash tool to run exactly `sleep 20`. When it finishes, reply with only the word done.")
        wait_for(
            "the sleep to start",
            lambda: any(
                block.get("type") == "tool_use"
                for record in records()[start:]
                if record.get("type") == "assistant"
                for block in record.get("message", {}).get("content", [])
                if isinstance(block, dict)
            ),
            60,
            screen,
        )
        steer = "Also put the word zeta after done in that same reply."
        outcome = send(steer, how="steer")
        check("sent by wt's mod as a steering message", outcome.get("transport") == "Mod" and outcome.get("unsteered") is None, outcome)
        wait_for("the turn to end", idle, 120, screen)
        later = records()[start:]
        taken = [r for r in later if r.get("type") == "attachment" and steer in str(r.get("attachment", {}).get("prompt", ""))]
        check("the running turn took it in, not a turn of its own", taken and steer not in user_texts(), [r.get("type") for r in later[-12:]])
        def replies() -> list[str]:
            return [
                block.get("text", "")
                for record in records()[start:]
                if record.get("type") == "assistant"
                for block in record.get("message", {}).get("content", [])
                if isinstance(block, dict) and block.get("type") == "text"
            ]

        wait_for("the reply to the steering message", lambda: any("zeta" in text.lower() for text in replies()), 60, screen)
        check("the turn finished its tool call and answered both in one reply", "done" in replies()[-1].lower(), replies()[-2:])
        check("nothing was interrupted", not any("Request interrupted" in json.dumps(r) for r in records()[start:]), "")
        leftovers = sorted(p.name for p in (inbox / "new").iterdir()) + sorted(p.name for p in (inbox / "cur").iterdir() if not p.name.endswith(".result"))
        check("no message is left in the inbox", not leftovers, leftovers)
        print("All six cases passed against a real Claude Code session.")
    finally:
        if starter and starter.poll() is None:
            starter.kill()
        subprocess.run(["tmux", "-S", str(socket), "kill-server"], env=env, timeout=5, capture_output=True)
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    main()
