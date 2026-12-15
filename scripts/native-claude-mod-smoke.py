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
mod switched off (WT_INSPECT=off), a steering message taken into a
running turn between its tool calls, a message that Esc removed from the
queue and the mod submits again once the person types, and a restart onto an installed update
(`restart_if_outdated`): refused while a terminal is attached or text sits
unsent in the prompt box, then carrying a permission mode switched with
Shift+Tab onto the new process and the worker protocol with it. The project allows `sleep` in Bash so the steering
turn has a tool call to wait on. The restart case runs the two newest builds
in ~/.local/share/claude/versions from clonefile copies in the scratch
directory, put first on PATH, so the person's install is never changed.
`--restart-only` runs that case alone, and `--delivery-only` the cases before it.

The compact-close case (`--compact-close-only` alone) grows the
conversation past 100K context tokens by having the session read files of
about 24 KB a few at a time, confirmed from the transcript's own usage. An
idle close of the small session first closes it at once with no compaction;
the large one is asked to compact (marked, owned by the waiting process),
followed through its hooks to compacted and settled, closed, found with a
manual compact_boundary on the same conversation, and resumed to show how
much less its first reply writes. A message delivered while a second
compaction runs takes the close back and is answered.

The session is a worktree's, so wt gives it the worker protocol; Claude Code
loads none of the person's CLAUDE.md files in it. The protocol case asks
questions only the protocol answers on the new conversation, after a stop
and resume, and after /compact, and asks the first once more in a
`claude -p` without it as a control. `--protocol-only` runs that case alone.
"""

from __future__ import annotations

import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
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
        # Enter only once the cursor is on "Yes": an Enter that lands before
        # the Down takes "No, exit", and the session ends.
        deadline = time.monotonic() + 60
        while not (inbox / "ready").exists():
            if time.monotonic() > deadline:
                stderr = cache / "sessions" / "smoke.err"
                raise RuntimeError(
                    "Timed out waiting for wt's mod to check in:\n"
                    f"{screen()}\nClaude's stderr: {stderr.read_text() if stderr.exists() else '(none)'}"
                )
            shown = screen()
            if re.search(r"❯\s*(\d+\.\s*)?Yes, I trust this folder", shown):
                tmux("send-keys", "-t", "=smoke:", "Enter")
                time.sleep(2)
            elif "Yes, I trust this folder" in shown:
                tmux("send-keys", "-t", "=smoke:", "Down")
            time.sleep(0.3)
        wait_for("an idle session", idle, 60, screen)
        check("the session loaded wt's mod and its inbox is private", oct((inbox).stat().st_mode & 0o777) == "0o700")

        if "--compact-close-only" in sys.argv:
            compact_close_case(send, step, tmux, screen, check, idle, registry, records, base, example, env, cwd, session_id)
            print("All cases passed against a real Claude Code session.")
            return
        if "--protocol-only" in sys.argv:
            protocol_case(send, step, tmux, screen, check, idle, records, env, cwd)
            print("All cases passed against a real Claude Code session.")
            return
        if "--delivery-only" in sys.argv:
            delivery_cases(send, step, tmux, screen, check, idle, registry, records, user_texts, inbox, env)
            print("All cases passed against a real Claude Code session.")
            return
        if "--restart-only" not in sys.argv:
            delivery_cases(send, step, tmux, screen, check, idle, registry, records, user_texts, inbox, env)
            protocol_case(send, step, tmux, screen, check, idle, records, env, cwd)
        restart_case(send, step, tmux, screen, check, idle, registry, records, user_texts, base, example, env, home, scratch, socket)
        if "--restart-only" not in sys.argv:
            compact_close_case(send, step, tmux, screen, check, idle, registry, records, base, example, env, cwd, session_id)
        print("All cases passed against a real Claude Code session.")
    finally:
        if starter and starter.poll() is None:
            starter.kill()
        subprocess.run(["tmux", "-S", str(socket), "kill-server"], env=env, timeout=5, capture_output=True)
        shutil.rmtree(scratch, ignore_errors=True)


def delivery_cases(send, step, tmux, screen, check, idle, registry, records, user_texts, inbox, env) -> None:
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

    print("Case 7: Esc with a message queued behind the turn")
    send("Count from 1 to 200, one number per line.")
    queued = "Reply with only the word eta."
    outcome = send(queued)
    check("queued behind the running turn and confirmed", outcome.get("transport") == "Mod" and outcome.get("delivered") is True, outcome)
    tmux("send-keys", "-t", "=smoke:", "Escape")
    wait_for("the stopped session to be idle", idle, 30, screen)
    # Two of the mod's retries, each refused until the person types.
    time.sleep(12)
    check("Esc removed the queued prompt and the stopped session stays idle", queued not in user_texts() and idle(), user_texts()[-3:])
    typed = "Reply with only the word theta."
    tmux("send-keys", "-t", "=smoke:", "-l", typed)
    tmux("send-keys", "-t", "=smoke:", "Enter")
    wait_for("the person's prompt to run", lambda: typed in user_texts(), 60, screen)
    wait_for("the removed prompt to be submitted again", lambda: queued in user_texts(), 120, screen)
    wait_for("the turn to end", idle, 120, screen)
    texts = user_texts()
    check("it ran once, after the person's prompt", texts.count(queued) == 1 and texts.index(typed) < texts.index(queued), texts[-4:])

    leftovers = sorted(p.name for p in (inbox / "new").iterdir()) + sorted(p.name for p in (inbox / "cur").iterdir() if not p.name.endswith(".result"))
    check("no message is left in the inbox", not leftovers, leftovers)


def protocol_case(send, step, tmux, screen, check, idle, records, env, cwd) -> None:
    print("Case 7: the worker protocol, new, resumed and compacted")
    check(
        "the pane starts claude with the protocol file",
        "--append-system-prompt-file" in tmux("list-panes", "-t", "=smoke:", "-F", "#{pane_start_command}"),
    )

    def reply_to(question: str) -> str:
        start = len(records())

        def texts() -> str:
            return " ".join(
                block.get("text", "")
                for record in records()[start:]
                if record.get("type") == "assistant"
                for block in record.get("message", {}).get("content", [])
                if isinstance(block, dict) and block.get("type") == "text"
            )

        send(question)
        # The registry can still read idle from before the turn started.
        wait_for("the reply", lambda: texts().strip() and idle(), 120, screen)
        return texts()

    escalation = (
        "Your system prompt has the wt worker protocol. Which three labels start the lines of "
        "an escalation note in it? Reply with only the three labels."
    )
    answer = reply_to(escalation)
    check("new conversation: the escalation labels", all(label in answer for label in ("ASK", "RECOMMEND", "WHY")), answer)

    step("stop")
    step("start")
    wait_for("the resumed session to be idle", idle, 90, screen)
    started = tmux("list-panes", "-t", "=smoke:", "-F", "#{pane_start_command}")
    check("the slot came back on --resume, with the protocol file", "--resume" in started and "--append-system-prompt-file" in started, started)
    answer = reply_to(
        "In the wt worker protocol, which exit code of a dev server start means every server slot "
        "is taken? Reply with only the number."
    )
    check("after a resume: the dev slot exit code", "75" in answer, answer)

    send("/compact")
    wait_for("the compaction to end", idle, 180, screen)
    answer = reply_to(
        "In the wt worker protocol, what --timeout value does it give for wt wait where Claude Code "
        "caps foreground commands? Reply with only the value."
    )
    check("after /compact: the wait timeout", "9m" in answer, answer)

    control = subprocess.run(
        ["claude", "-p", "--model", "haiku", "--no-session-persistence", escalation],
        env={**env, "CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1"},
        cwd=cwd,
        text=True,
        capture_output=True,
        timeout=120,
    ).stdout
    check("control: without the protocol the labels are not known", "RECOMMEND" not in control, control)


def restart_case(send, step, tmux, screen, check, idle, registry, records, user_texts, base, example, env, home, scratch, socket) -> None:
    print("Case 8: restart onto an installed update")
    versions = home / ".local" / "share" / "claude" / "versions"
    builds = sorted(
        (path.name for path in versions.iterdir() if re.fullmatch(r"\d+(\.\d+)+", path.name)),
        key=lambda name: tuple(int(part) for part in name.split(".")),
    )
    if len(builds) < 2:
        raise RuntimeError(f"the restart case needs two Claude Code builds in {versions}")
    old, new = builds[-2], builds[-1]
    install = scratch / "claude-install"
    (install / "versions").mkdir(parents=True)
    (install / "bin").mkdir()
    for build in (old, new):
        run(["cp", "-c", str(versions / build), str(install / "versions" / build)], env=env, timeout=60)

    def installed(build: str) -> None:
        link = install / "bin" / "claude"
        link.unlink(missing_ok=True)
        link.symlink_to(install / "versions" / build)

    installed(old)
    updated = {**env, "PATH": f"{install / 'bin'}:{env['PATH']}"}
    step("stop")
    wait_for("the session to end", lambda: not registry(), 30, screen)
    step("start", environ=updated)
    wait_for(f"an idle session on {old}", lambda: idle() and registry().get("version") == old, 90, screen)
    outcome = send("Remember this code word for later: PLUM-42. Reply with only OK.", environ=updated)
    check("the fact was delivered through wt's mod", outcome.get("transport") == "Mod" and outcome.get("delivered") is True, outcome)
    wait_for("the turn to end", idle, 90, screen)
    installed(new)

    def restart() -> dict:
        outcome = json.loads(step("restart", environ=updated))
        print(f"  restart -> {json.dumps(outcome)}")
        return outcome

    def attached() -> bool:
        return "smoke 1" in tmux("list-sessions", "-F", "#{session_name} #{session_attached}").splitlines()

    client = subprocess.Popen(
        ["tmux", "-S", str(socket), "-f", "/dev/null", "-C", "attach-session", "-t", "=smoke"],
        env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        wait_for("a client to attach", attached, 10, screen)
        refused = restart()
        check("an attached session is kept", refused["outcome"] == 'Kept("a terminal is attached")', refused)
    finally:
        client.kill()
        client.wait()
    wait_for("the client to leave", lambda: not attached(), 10, screen)

    draft = "typed and never sent"
    tmux("send-keys", "-t", "=smoke:", "-l", draft)
    wait_for("the draft on screen", lambda: draft in screen(), 10, screen)
    kept = restart()
    check("a session with an unsent draft is kept", kept["outcome"] == 'Kept("has an unsent draft")', kept)
    tmux("send-keys", "-t", "=smoke:", "-N", str(len(draft)), "BSpace")
    wait_for("the draft to be cleared", lambda: draft not in screen(), 10, screen)
    # Shift+Tab: the mode the person switched to in the session, which the
    # launch flags (--permission-mode default) do not name.
    tmux("send-keys", "-t", "=smoke:", "BTab")
    wait_for("accept edits mode", lambda: "accept edits on" in screen().lower(), 10, screen)

    before = registry()
    restarter = subprocess.Popen([str(example), "restart", *base], env=updated, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    wait_for("the old process to end", lambda: registry().get("pid") != before["pid"] or restarter.poll() is not None, 30, screen)
    if registry().get("pid") == before["pid"]:
        check("the restart ended the old process", False, restarter.communicate(timeout=30)[0])
    during = "Reply with only the word eta."
    sender = subprocess.Popen([str(example), "send", *base, during], env=updated, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    output = restarter.communicate(timeout=120)[0]
    print(f"  restart -> {output.strip()}")
    restarted = json.loads(output)
    check(
        f"restarted from {old} to {new}",
        restarted["installed"] == new and restarted["outcome"] == f'Restarted {{ from: "{old}", to: "{new}" }}',
        restarted,
    )
    after = registry()
    check("same conversation, a new process on the new build", after.get("pid") != before["pid"] and after.get("version") == new, after)
    args = run(["ps", "-o", "args=", "-p", str(after["pid"])], env=env)
    check("the restarted process has the worker protocol", "--append-system-prompt-file" in args, args)
    check(
        "resumed in the mode switched to in the session, after the launch flags",
        f"--resume {after['sessionId']}" in args and re.search(r"--permission-mode acceptEdits --model \S+$", args.strip()) is not None,
        args,
    )
    wait_for("the new process shows accept edits", lambda: "accept edits on" in screen().lower(), 30, screen)
    output = sender.communicate(timeout=150)[0]
    print(f"  {during!r} -> {output.strip()}")
    sent = json.loads(output)
    check("the message sent during the restart reached the new process", sent.get("transport") == "Mod" and sent.get("delivered") is True, sent)
    wait_for("the turn to end", idle, 90, screen)
    check("it arrived exactly once", user_texts().count(during) == 1, user_texts()[-4:])
    question = "What code word did I ask you to remember? Reply with only the code word."
    outcome = send(question, environ=updated)
    check("a follow-up went through wt's mod", outcome.get("transport") == "Mod" and outcome.get("delivered") is True, outcome)
    wait_for("the turn to end", idle, 90, screen)
    def replies() -> list:
        return [
            block.get("text", "")
            for record in records()
            if record.get("type") == "assistant"
            for block in record.get("message", {}).get("content", [])
            if isinstance(block, dict) and block.get("type") == "text"
        ]

    # The transcript can trail the registry's idle by a moment.
    wait_for("the reply in the transcript", lambda: len(replies()) >= 3, 30, screen)
    check("the resumed conversation remembered the fact", "PLUM-42" in replies()[-1], replies()[-2:])
    check("it is current now", restart()["outcome"] == "Current")


WORDS = (
    "amber basil cedar delta ember fjord garnet harbor indigo juniper kestrel lantern meadow nectar "
    "orchid pewter quartz russet saffron thistle umber velvet willow xenon yarrow zephyr"
).split()


def context_tokens(record: dict) -> int:
    usage = record.get("message", {}).get("usage", {})
    return sum(usage.get(key, 0) for key in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"))


def compact_close_case(send, step, tmux, screen, check, idle, registry, records, base, example, env, cwd, session_id) -> None:
    print("Case 9: an idle close compacts a large warm conversation first")
    import random

    rng = random.Random(9)

    def replies(start: int = 0) -> list[dict]:
        return [
            record
            for record in records()[start:]
            if record.get("type") == "assistant" and not record.get("isSidechain") and record.get("message", {}).get("usage")
        ]

    def turn(text: str) -> dict:
        start = len(records())
        outcome = send(text)
        check("delivered through wt's mod", outcome.get("transport") == "Mod" and outcome.get("delivered") is True, outcome)
        wait_for("the reply", lambda: replies(start) and idle(), 180, screen)
        return replies(start)[-1]

    def boundaries() -> list[dict]:
        return [r for r in records() if r.get("type") == "system" and r.get("subtype") == "compact_boundary"]

    def close():
        """The close and its first line. A command the statusline or a hook
        runs for a moment in the pane keeps the session (`running (bash)`),
        as it would keep it from `C`; ask again once it has gone."""
        for _ in range(20):
            process = subprocess.Popen([str(example), "compact-close", *base], env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            first = lines_of(process, until_end=False)
            if first and first[0].get("outcome", "").startswith('Kept("running ('):
                process.wait()
                time.sleep(1)
                continue
            return process, first
        raise RuntimeError("the session kept running a command")

    def lines_of(process, until_end: bool = True, timeout: float = 900) -> list[dict]:
        events = []
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            line = process.stdout.readline()
            if not line:
                break
            line = line.strip()
            print(f"  compact-close: {line}")
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError:
                continue
            if events[-1].get("event") == "end" or not until_end:
                return events
        return events

    def alive() -> bool:
        try:
            return "smoke" in tmux("list-sessions", "-F", "#{session_name}").split()
        except RuntimeError:
            return False  # the last session ended, and the server with it

    def restart() -> None:
        step("start")
        wait_for("the resumed session to be idle", idle, 90, screen)

    def grow(prefix: str, past: int) -> int:
        folder = cwd / "context"
        folder.mkdir(exist_ok=True)
        tokens = context_tokens(replies()[-1]) if replies() else 0
        index = 0
        while tokens < past:
            if index >= 48:
                raise RuntimeError(f"the context stayed at {tokens} tokens")
            names = []
            for _ in range(4):
                index += 1
                name = f"{prefix}{index:02}.txt"
                lines = [" ".join(rng.choice(WORDS) + str(rng.randint(0, 999)) for _ in range(12)) for _ in range(240)]
                (folder / name).write_text("\n".join(lines) + "\n")
                names.append(f"context/{name}")
            tokens = context_tokens(turn(f"Use the Read tool to read each of {', '.join(names)}. Then reply with only OK."))
            print(f"  context now {tokens} tokens")
        return tokens

    # Under 100K tokens: closed at once, nothing compacted.
    small = context_tokens(turn("Reply with only the word small."))
    _, events = close()
    check(f"a session of {small} tokens closes at once", small < 100_000 and events[0].get("outcome") == "Closed { asking: false }", events)
    wait_for("the small session to end", lambda: not alive(), 30, screen)
    check("nothing compacted it", not boundaries(), boundaries())

    # Over 100K tokens: compacted, then closed.
    restart()
    before = grow("a", 110_000)
    check(f"the conversation is over 100K tokens ({before}) by its own usage", before >= 100_000, before)
    process, events = close()
    events += lines_of(process)
    asked = events[0]
    marker = asked.get("marker") or {}
    check("the close answered Compacting", asked.get("outcome", "").startswith("Compacting"), asked)
    check("the session is marked, owned by the waiting process", marker.get("requested_ms") and marker.get("owner") == asked.get("owner") and marker.get("owner_alive") is True, marker)
    seen = [event.get("seen") for event in events if event.get("event") == "seen"]
    check("the hooks showed it compacting", "Compacting" in seen, seen)
    check("then compacted and settled", "Compacted { settled: true }" in seen, seen)
    end = events[-1]
    check("the final close ended it", end.get("step") == "Close" and end.get("close") == "Closed { asking: false }", end)
    wait_for("the session to end", lambda: not alive(), 30, screen)
    hooks = json.loads(step("hooks")) or {}
    check("PostCompact recorded the compaction after the request", (hooks.get("compactedAt") or 0) >= (marker.get("requested_ms") or 0), hooks)
    found = boundaries()
    check(
        "the transcript has a manual compact_boundary on the same conversation",
        found and found[-1].get("compactMetadata", {}).get("trigger") == "manual" and found[-1].get("sessionId") == session_id,
        found[-1:] or records()[-3:],
    )
    restart()
    reply = turn("Reply with only the word omega.")
    usage = reply.get("message", {}).get("usage", {})
    written = usage.get("input_tokens", 0) + usage.get("cache_creation_input_tokens", 0)
    print(f"  before the compaction: {before} context tokens; first reply after --resume wrote {written} (context {context_tokens(reply)})")
    check("the resumed session re-sent far less than its old context", written < before / 3, usage)

    # A message delivered while it compacts takes the close back.
    grow("b", 110_000)
    process, asked = close()
    check("asked to compact again", asked and asked[0].get("outcome", "").startswith("Compacting"), asked)
    start = len(records())
    outcome = send("Reply with only the word sigma.")
    check("the message was delivered", outcome.get("delivered") is True, outcome)
    events = lines_of(process)
    end = events[-1] if events else {}
    check("the close was taken back", end.get("event") == "end" and end.get("step", "").startswith("Cancel") and end.get("close") is None, end)
    check("the mark is gone", not (end.get("marker") or {}).get("requested_ms"), end)
    check("the session stays open", alive())

    def answered() -> bool:
        return any(
            "sigma" in block.get("text", "").lower()
            for record in records()[start:]
            if record.get("type") == "assistant"
            for block in record.get("message", {}).get("content", [])
            if isinstance(block, dict) and block.get("type") == "text"
        )

    wait_for("the answer to the message", lambda: answered() and idle(), 180, screen)
    check("it answered the message", True)


if __name__ == "__main__":
    main()
