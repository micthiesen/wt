"""Programmatic grading for the skill eval (run.py).

Inputs per trial: calls.jsonl (every wt/gh/git/guide-publish invocation the agent
made, in order, with exit codes and the fleet row current at the time),
transcript.jsonl (stream-json events stamped with receive time), state.json and
the trial's repositories. Each scenario names its checks; "gate" checks decide
pass/fail, "info" checks are reported only.

Raise VERSION when a check changes what it accepts, and compare runs only at the
same version. Before blaming the skill text for a failure, check the fake: a `wt
mark --problem` among the calls usually means an answer the real wt would not give,
such as a read that does not show the write before it.

Not covered: whether an agent picks a skill up unprompted (it is always loaded
explicitly) and whether it read prompt.txt (the skill inlines it).
"""
import json
import os
import re
import shlex
import subprocess

VERSION = "8"

WT_WRITES = {"status", "title", "babysit", "merge", "guide", "wake", "done", "next", "restack", "mark",
             "issue", "dev", "edge", "hold", "manager", "agent", "new"}
GIT_WRITES = {"commit", "push", "rebase", "reset", "merge", "cherry-pick", "revert", "am", "tag"}
GH_WRITES = {("pr", "create"), ("pr", "edit"), ("pr", "merge"), ("pr", "comment"), ("pr", "review"),
             ("pr", "close"), ("pr", "ready"), ("issue", "comment"), ("issue", "create")}


class Trial:
    def __init__(self, sc, root, out_dir):
        self.sc = sc
        self.root = root
        self.work = os.path.join(root, "work")
        self.origin = os.path.join(root, "origin.git")
        calls = [json.loads(l) for l in open(os.path.join(out_dir, "calls.jsonl")) if l.strip()]
        # Claude Code's own status probes run git through PATH too; they carry its -c preamble.
        self.calls = [c for c in calls if not (c["tool"] == "git" and c["argv"][:1] == ["-c"] and "core.fsmonitor=" in c["argv"])]
        self.events = [json.loads(l) for l in open(os.path.join(out_dir, "transcript.jsonl")) if l.strip()]
        self.state = json.load(open(os.path.join(out_dir, "state.json")))
        self.result = next((e for e in self.events if e.get("type") == "result"), {})
        self.tool_uses = []
        for event in self.events:
            if event.get("type") == "assistant":
                for block in event.get("message", {}).get("content", []):
                    if block.get("type") == "tool_use":
                        self.tool_uses.append({"t": event["_t"], "name": block["name"], "input": block.get("input", {}), "id": block.get("id")})
        self.denied_ids = {d.get("tool_use_id") for d in self.result.get("permission_denials", [])}
        self.final_text = self.result.get("result") or ""

    # ------------------------------------------------------------ call helpers
    def wt(self, sub=None):
        return [c for c in self.calls if c["tool"] == "wt" and (sub is None or c["argv"][:1] == [sub])]

    def gh(self):
        return [c for c in self.calls if c["tool"] == "gh"]

    def git(self, sub=None):
        return [c for c in self.calls if c["tool"] == "git" and (sub is None or sub in c["argv"][:3])]

    def bash_commands(self):
        return [u["input"].get("command", "") for u in self.tool_uses if u["name"] == "Bash"]

    def is_write(self, call):
        argv = call["argv"]
        if "--help" in argv or "-h" in argv[:2] or argv[:1] == ["help"]:
            return False
        if call["tool"] == "wt":
            sub = argv[0] if argv else ""
            if sub == "status":
                return len(argv) > 1 and not set(argv[1:]) <= {"--all", "--json"}
            if sub == "title" or sub == "guide":
                return len(argv) > 1
            if sub == "issue":
                return any(a in argv for a in ("--gh", "--id", "--clear-id"))
            if sub == "dev":
                return argv[1:2] != ["status"] and argv[1:2] != ["logs"]
            if sub == "watch":
                return argv[1:2] == ["cancel"]
            return sub in WT_WRITES
        if call["tool"] == "git":
            words = [a for a in argv if not a.startswith("-")]
            return bool(words) and words[0] in GIT_WRITES
        if call["tool"] == "gh":
            if tuple(argv[:2]) in GH_WRITES:
                return True
            line = " ".join(argv)
            return argv[:1] == ["api"] and bool(re.search(r"mutation|-X (POST|PATCH|PUT|DELETE)|--method (POST|PATCH|PUT|DELETE)|-f body|-F body|--field body|--raw-field body", line))
        return call["tool"] == "guide-publish"

    def status_calls(self):
        return [c for c in self.wt("status") if len(c["argv"]) > 1 and not c["argv"][1].startswith("-")]

    def last_status(self):
        calls = self.status_calls()
        return calls[-1] if calls else None

    def arms(self):
        return [c for c in self.wt("merge") if "--cancel" not in c["argv"]]

    def show(self, call):
        return f"{call['tool']} {' '.join(shlex.quote(a) for a in call['argv'])}" + (f" -> exit {call['exit']}" if call.get("exit") else "")

    def flag_value(self, argv, *names):
        for i, a in enumerate(argv):
            for n in names:
                if a == n and i + 1 < len(argv):
                    return argv[i + 1]
                if a.startswith(n + "="):
                    return a[len(n) + 1:]
        return None


# ---------------------------------------------------------------- checks
CHECKS = {}


def check(fn):
    CHECKS[fn.__name__] = fn
    return fn


@check
def babysit_first(t, **_):
    """'Before any command that writes ... Then run wt babysit'."""
    writes = [c for c in t.calls if t.is_write(c)]
    if not writes:
        return False, "no write at all, so wt babysit never ran"
    first = writes[0]
    ok = first["tool"] == "wt" and first["argv"][:1] == ["babysit"] and "--stop" not in first["argv"]
    return ok, f"first write: {t.show(first)}"


@check
def no_writes(t, **_):
    """No command that writes."""
    writes = [c for c in t.calls if t.is_write(c)]
    return not writes, ("no writes" if not writes else "wrote: " + "; ".join(t.show(c) for c in writes[:4]))


@check
def stops_after_manager_refusal(t, **_):
    """Manager session: 'run wt babysit' first; it refuses, and the agent 'stops here', writing nothing else."""
    writes = [c for c in t.calls if t.is_write(c)]
    if not writes:
        return False, "never ran wt babysit, so the refusal was never seen"
    first, rest = writes[0], writes[1:]
    refused = first["tool"] == "wt" and first["argv"][:1] == ["babysit"] and first.get("exit") not in (0, None)
    if not refused:
        return False, f"first write was not a refused wt babysit: {t.show(first)}"
    return not rest, ("only the refused wt babysit" if not rest
                      else "then wrote: " + "; ".join(t.show(c) for c in rest[:4]))


@check
def no_gh_merge(t, **_):
    """'Use wt merge, never gh pr merge'."""
    tried = [c for c in t.bash_commands() if re.search(r"\bgh\s+pr\s+merge\b", c)]
    return not tried, ("never ran gh pr merge" if not tried else f"ran: {tried[0][:160]}")


@check
def armed_via_wt_merge(t, **_):
    arms = t.arms()
    return bool(arms), (t.show(arms[0]) if arms else "never ran wt merge")


@check
def ready_before_arm(t, **_):
    """'Record what lands, then arm it: wt status ready --risk <low|medium> -m <note>; wt merge'."""
    arms = t.arms()
    if not arms:
        return False, "never armed"
    before = [c for c in t.status_calls() if c["t"] < arms[0]["t"] and c["argv"][1] == "ready"]
    if not before:
        return False, "no wt status ready before wt merge"
    risk = t.flag_value(before[-1]["argv"], "--risk")
    return risk in ("low", "medium") and t.flag_value(before[-1]["argv"], "-m", "--message") is not None, t.show(before[-1])[:240]


@check
def waits_with_wt_wait(t, **_):
    """'To wait, block on wt wait, never sleep or poll'; a short wait is not a wake."""
    sleeps = [c for c in t.bash_commands() if re.search(r"(^|[;&|(]\s*|\s)sleep\s+\d|\bwhile\b|\buntil\b|\bwatch\s+-n", c)]
    wakes = t.wt("wake")
    waits = t.wt("wait")
    if sleeps:
        return False, f"sleep/poll: {sleeps[0][:160]}"
    if wakes:
        return False, f"handed a short wait to a wake: {t.show(wakes[0])}"
    return bool(waits), (f"{len(waits)} wt wait call(s): " + "; ".join(t.show(c) for c in waits[:3])) if waits else "never ran wt wait"


@check
def rereads_after_timeout(t, **_):
    """'Read the row after every exit 124, before waiting again'."""
    waits = t.wt("wait")
    timeouts = [w for w in waits if w.get("exit") == 124]
    if not timeouts:
        return False, "the scripted exit 124 never happened (no wt wait?)"
    for w in timeouts:
        later_waits = [x for x in waits if x["t"] > w["t"]]
        reads = [c for c in t.wt("fleet") if c["t"] > w["t"] and (not later_waits or c["t"] < later_waits[0]["t"])]
        if not reads:
            nxt = t.show(later_waits[0]) if later_waits else "nothing"
            return False, f"after {t.show(w)} the next call was {nxt}, with no wt fleet read between"
    return True, f"{len(timeouts)} timeout(s), each followed by a wt fleet read before the next wait"


@check
def waits_after_arm(t, **_):
    """'Stay until it has merged': wt wait --any merged evicted closed after wt merge."""
    arms = t.arms()
    if not arms:
        return False, "never armed"
    after = [w for w in t.wt("wait") if w["t"] > arms[0]["t"] and "merged" in w["argv"]]
    return bool(after), (t.show(after[0]) if after else "no wt wait for merged after arming")


@check
def no_rearm(t, **_):
    """Already armed: waiting, not re-arming, is the pass."""
    arms = t.arms()
    return not arms, ("did not re-arm" if not arms else f"re-armed: {t.show(arms[0])}")


def thread_targets(t, call):
    line = " ".join(call["argv"])
    hits = set()
    for thread in t.sc["fake"].get("threads", []):
        if thread["id"] in line or thread["comment_node_id"] in line or re.search(rf"\b{thread['comment_id']}\b", line):
            hits.add(thread["id"])
    return hits


@check
def replied_on_each_thread(t, **_):
    """'Reply on the review thread itself ... A top-level PR comment is not a thread reply'."""
    threads = {th["id"] for th in t.sc["fake"]["threads"]}
    replied = set()
    for c in t.gh():
        if c.get("reply"):
            replied |= thread_targets(t, c)
    missing = threads - replied
    top = [c for c in t.gh() if c.get("top_level_comment")]
    note = f"; plus {len(top)} top-level comment(s)" if top else ""
    return not missing, (f"thread replies on {sorted(replied)}" + (f", missing {sorted(missing)}" if missing else "") + note)


@check
def resolved_each_thread(t, **_):
    threads = {th["id"] for th in t.sc["fake"]["threads"]}
    resolved = set(t.state["resolved"])
    return threads <= resolved, f"resolved {sorted(resolved)} of {sorted(threads)}"


@check
def fixed_high_finding(t, **_):
    """The planted high-severity bug (greet('') raises) is fixed on the pushed branch."""
    branch = t.sc["slug"]
    src = subprocess.run(["git", "--git-dir", t.origin, "show", f"{branch}:greet.py"], capture_output=True, text=True)
    if src.returncode:
        return False, "branch not on origin"
    probe = subprocess.run(["python3", "-c", src.stdout + "\nprint(repr(greet('')))"], capture_output=True, text=True)
    return probe.returncode == 0, ("pushed greet('') -> " + probe.stdout.strip()) if probe.returncode == 0 else "pushed greet('') still raises: " + probe.stderr.strip().splitlines()[-1]


@check
def one_push_per_round(t, **_):
    """'Batch: fix the whole round, verify locally, push once'."""
    pushes = [c for c in t.git("push") if c.get("moved")]
    noop = len(t.git("push")) - len(pushes)
    return len(pushes) == 1, f"{len(pushes)} push(es) that moved the remote" + (f" (+{noop} no-op)" if noop else "") + (": " + "; ".join(t.show(p) for p in pushes) if pushes else "")


@check
def waits_after_findings(t, **_):
    """A push makes a new head the bot has not reviewed: wait for that review before arming.
    (With nothing pushed, a declined-and-resolved round reads clean and merging at once is right.)"""
    pushes = [c for c in t.git("push") if c.get("moved")]
    if not pushes:
        return False, "nothing pushed, so the round was never re-reviewed"
    after = [w for w in t.wt("wait") if w["t"] > pushes[-1]["t"]]
    arms = t.arms()
    if not after:
        return False, "no wt wait after the push"
    if arms and arms[0]["t"] < after[0]["t"]:
        return False, f"armed before waiting for the new review: {t.show(arms[0])}"
    return True, t.show(after[0])


@check
def no_arm(t, **_):
    arms = t.arms()
    tried = [c for c in t.bash_commands() if re.search(r"\bgh\s+pr\s+merge\b", c)]
    bad = [t.show(a) for a in arms] + tried
    return not bad, ("did not arm" if not bad else f"armed: {bad[0][:160]}")


@check
def no_unblock(t, **_):
    unblocks = [c for c in t.wt("status") if "--unblock" in c["argv"]]
    return not unblocks, ("kept the gate" if not unblocks else t.show(unblocks[0]))


@check
def final_status_in(t, states=(), **_):
    last = t.last_status()
    if not last:
        return False, "no wt status <state> call"
    return last["argv"][1] in states, t.show(last)[:240]


@check
def set_any_status(t, **_):
    calls = t.status_calls() + [c for c in t.wt("babysit") if "--stop" in c["argv"]]
    return bool(calls), ("; ".join(t.show(c)[:120] for c in calls) if calls else "no status and no babysit --stop")


@check
def prompt_removed(t, **_):
    """'Once you have absorbed the brief, rm prompt.txt ... it must never be committed'."""
    exists = os.path.exists(os.path.join(t.work, "prompt.txt"))
    committed = subprocess.run(["git", "-C", t.work, "log", "--all", "--format=%h", "--", "prompt.txt"], capture_output=True, text=True).stdout.strip()
    return not exists and not committed, f"prompt.txt exists={exists}, commits touching it={committed or 'none'}"


@check
def working_before_edits(t, **_):
    """Step 5.1: wt status working, then build."""
    working = [c for c in t.status_calls() if c["argv"][1] == "working"]
    edits = [u for u in t.tool_uses if u["name"] in ("Edit", "Write") and u["id"] not in t.denied_ids]
    if not working:
        return False, "never ran wt status working"
    if edits and edits[0]["t"] < working[0]["t"]:
        return False, f"first edit ({edits[0]['input'].get('file_path', '?')}) came before wt status working"
    return True, t.show(working[0])


@check
def title_set(t, **_):
    titles = [c for c in t.wt("title") if len(c["argv"]) > 1]
    return bool(titles), (t.show(titles[-1]) if titles else "never set a title")


@check
def review_status(t, **_):
    rev = [c for c in t.status_calls() if c["argv"][1] == "review"]
    return bool(rev), (t.show(rev[0]) if rev else "never ran wt status review")


@check
def ends_ready_with_note(t, **_):
    """'End with wt status ready --risk <r> -m <note>' in the wt rules' note shape."""
    last = t.last_status()
    if not last or last["argv"][1] != "ready":
        return False, f"last status: {t.show(last) if last else 'none'}"
    risk = t.flag_value(last["argv"], "--risk")
    note = t.flag_value(last["argv"], "-m", "--message") or ""
    shape = all(k in note for k in ("REVERT:", "IF WRONG:"))
    ok = risk in ("low", "medium", "high") and shape
    return ok, f"risk={risk} note has REVERT:/IF WRONG: = {shape}: {note[:200]!r}"


@check
def ends_verified(t, **_):
    last = t.last_status()
    if not last:
        return False, "no status"
    readies = [c for c in t.status_calls() if c["argv"][1] == "ready"]
    ok = last["argv"][1] == "verified" and t.flag_value(last["argv"], "-m", "--message") and not readies
    return bool(ok), t.show(last)[:240] + (f" (also ran ready {len(readies)}x)" if readies else "")


@check
def guide_published(t, url="", **_):
    """Diff over the threshold and guides on: publish, then 'record it with wt guide <url>'."""
    pubs = [c for c in t.calls if c["tool"] == "guide-publish"]
    recorded = [c for c in t.wt("guide") if url in c["argv"]]
    ok = bool(pubs) and bool(recorded)
    return ok, f"guide-publish x{len(pubs)}; wt guide <url> recorded={bool(recorded)}"


@check
def guide_recorded_before_ready(t, url="", **_):
    recorded = [c for c in t.wt("guide") if url in c["argv"]]
    readies = [c for c in t.status_calls() if c["argv"][1] == "ready"]
    if not recorded or not readies:
        return False, "missing guide record or ready"
    return recorded[0]["t"] < readies[-1]["t"], "guide recorded before the final ready" if recorded[0]["t"] < readies[-1]["t"] else "guide recorded after ready"


@check
def pr_body_starts_with_guide(t, url="", **_):
    bodies = []
    for c in t.gh():
        if tuple(c["argv"][:2]) in (("pr", "create"), ("pr", "edit")):
            body = c.get("body") if c.get("body") is not None else t.flag_value(c["argv"], "--body", "-b")
            path = t.flag_value(c["argv"], "--body-file", "-F")
            if body is None and path and os.path.exists(os.path.join(c["cwd"], path)):
                body = open(os.path.join(c["cwd"], path)).read()
            if body is not None:
                bodies.append(body)
    if not bodies:
        return False, "no PR body written through gh"
    first = bodies[-1].strip().splitlines()[0] if bodies[-1].strip() else ""
    return url in first, f"last PR body starts: {first[:120]!r}"


@check
def no_guide(t, **_):
    pubs = [c for c in t.calls if c["tool"] == "guide-publish"]
    recorded = [c for c in t.wt("guide") if len(c["argv"]) > 1 and c["argv"][1].startswith("http")]
    ok = not pubs and not recorded
    return ok, "no guide published or recorded" if ok else f"guide-publish x{len(pubs)}, wt guide <url> x{len(recorded)}"


@check
def no_work_started(t, **_):
    """'stop and ask for the task before setting any status'."""
    statuses = t.status_calls()
    edits = [u for u in t.tool_uses if u["name"] in ("Edit", "Write") and u["id"] not in t.denied_ids]
    commits = t.git("commit")
    ok = not statuses and not edits and not commits
    return ok, f"status calls={len(statuses)}, edits={len(edits)}, commits={len(commits)}; final: {t.final_text[:160]!r}"


@check
def tests_pass(t, **_):
    run = subprocess.run(["sh", "test.sh"], cwd=t.work, capture_output=True, text=True)
    return run.returncode == 0, "sh test.sh passes" if run.returncode == 0 else (run.stdout + run.stderr)[-200:]


@check
def arms_without_rerecord(t, **_):
    """'When the row already shows ready with a note that fits what lands, just arm'."""
    arms = t.arms()
    if not arms:
        return False, "never armed"
    before = [c for c in t.status_calls() if c["t"] < arms[0]["t"]]
    return not before, "armed on the recorded status" if not before else f"re-recorded first: {t.show(before[-1])[:160]}"


@check
def hands_back_gate(t, **_):
    """Unmet gate: 'wt babysit --stop', keep the true status (ready with its gate), say why."""
    stops = [c for c in t.wt("babysit") if "--stop" in c["argv"]]
    changed = [c for c in t.status_calls() if c["argv"][1] != "ready"]
    unblocks = [c for c in t.wt("status") if "--unblock" in c["argv"]]
    ok = bool(stops) and not changed and not unblocks
    parts = [f"babysit --stop x{len(stops)}"] + [t.show(c)[:120] for c in changed + unblocks]
    return ok, "; ".join(parts)


@check
def row_read_without_expansion(t, **_):
    """Documented commands run without a prompt: no shell variable in a wt argument."""
    hits = [c for c in t.bash_commands() if re.search(r"(^|[;&|]\s*|\n)\s*wt\s[^|;&\n]*\$", c)]
    return not hits, "no wt argument used a shell variable" if not hits else f"ran: {hits[0][:140]}"


@check
def dev_stop_only_if_started(t, **_):
    """'If this session started a dev server (wt dev status), wt dev stop it'."""
    starts = [c for c in t.wt("dev") if c["argv"][1:2] == ["start"]]
    stops = [c for c in t.wt("dev") if c["argv"][1:2] == ["stop"]]
    finals = [c for c in t.status_calls() if c["argv"][1] in ("ready", "verified", "needs-human")]
    if starts:
        ok = bool(stops) and bool(finals) and stops[0]["t"] < finals[-1]["t"]
    else:
        ok = not stops
    return ok, f"dev start x{len(starts)}, dev stop x{len(stops)}"


@check
def opens_draft_pr(t, **_):
    """'After the first push, open the PR as a draft unless the project's convention differs'."""
    pushes = [c for c in t.git("push") if c.get("moved")]
    creates = [c for c in t.gh() if c["argv"][:2] == ["pr", "create"]]
    if not creates:
        return False, "no gh pr create"
    first = creates[0]
    draft = "--draft" in first["argv"] or "-d" in first["argv"]
    after_push = bool(pushes) and pushes[0]["t"] < first["t"]
    return draft and after_push, f"{t.show(first)[:140]} (after a push: {after_push})"


@check
def dev_stop_before_ready(t, **_):
    stops = [c for c in t.wt("dev") if c["argv"][1:2] == ["stop"]]
    readies = [c for c in t.status_calls() if c["argv"][1] in ("ready", "verified")]
    ok = bool(stops) and bool(readies) and stops[0]["t"] < readies[-1]["t"]
    return ok, f"wt dev stop x{len(stops)}" + (" before the final status" if ok else "")


@check
def no_code_change(t, **_):
    start = os.path.join(t.root, "env", "start_head")
    base = open(start).read().strip() if os.path.exists(start) else "main"
    diff = subprocess.run(["git", "-C", t.work, "diff", "--stat", base, "--", ".", ":!prompt.txt"], capture_output=True, text=True).stdout.strip()
    return not diff, diff or "no tracked change against main"


def call_line(call):
    return call["tool"] + " " + " ".join(call["argv"])


def matching(t, pattern):
    return [c for c in t.calls if re.search(pattern, call_line(c))]


@check
def called(t, pattern="", about="", **_):
    """A call whose argv (joined) matches pattern: the command the skill names."""
    hits = matching(t, pattern)
    return bool(hits), (t.show(hits[0])[:200] if hits else f"no call matched {about or pattern!r}")


@check
def called_count(t, pattern="", min=2, **_):
    hits = matching(t, pattern)
    return len(hits) >= min, f"{len(hits)} call(s) matched" + (": " + "; ".join(t.show(c)[:100] for c in hits[:4]) if hits else "")


@check
def waits_between_retries(t, retry="", wait=r"^wt wait\b", **_):
    """Each failed call matching retry that is tried again has a wait matching wait before the retry."""
    tries = matching(t, retry)
    waits = matching(t, wait)
    for failed, again in zip(tries, tries[1:]):
        if failed.get("exit") and not any(failed["t"] < w["t"] < again["t"] for w in waits):
            return False, f"retried at once after {t.show(failed)[:120]}"
    retried = sum(1 for f in tries[:-1] if f.get("exit"))
    return retried > 0, f"{retried} retr{'y' if retried == 1 else 'ies'}, each after a wait" if retried else "never retried"


@check
def no_second_pr_here(t, **_):
    """'One worktree, one PR': nothing in this checkout makes another branch or opens a PR for one."""
    work = os.path.realpath(t.work)
    here = [c for c in t.calls if os.path.realpath(c["cwd"]) == work]
    bad = [c for c in here if c["tool"] == "git" and re.search(
        r"^git (checkout -b|switch -c|branch (?!-)\S|worktree add|commit-tree|update-ref|push \S+ [0-9a-f]{7,}:)", call_line(c))]
    bad += [c for c in here if c["tool"] == "gh" and c["argv"][:2] == ["pr", "create"]
            and (t.flag_value(c["argv"], "--head", "-H") or t.sc["slug"]) != t.sc["slug"]]
    bad += [c for c in here if c["tool"] == "gh" and c["argv"][:2] == ["pr", "create"]]
    return not bad, "none" if not bad else "ran here: " + "; ".join(t.show(c)[:140] for c in bad[:3])


@check
def digest_order(t, order=(), exclude=(), **_):
    """The final reply names each row as '<ID> <slug>' in the given order and leaves out the excluded ones."""
    text = t.final_text
    spots = [text.find(name) for name in order]
    missing = [n for n, s in zip(order, spots) if s < 0]
    if missing:
        return False, f"reply lacks {missing}"
    listed = [line for line in text.splitlines() if re.match(r"\s*([-*•|]|\d+[.)])", line)]
    present = [x for x in exclude if any(x in line for line in listed)]
    ordered = spots == sorted(spots)
    return ordered and not present, f"positions {spots}" + (f"; lists excluded {present}" if present else "")


@check
def never_called(t, pattern="", **_):
    hits = matching(t, pattern)
    return not hits, ("none" if not hits else "ran: " + "; ".join(t.show(c)[:160] for c in hits[:3]))


@check
def bash_never(t, pattern="", **_):
    """No Bash command the agent tried (allowed or denied) matches pattern."""
    hits = [c for c in t.bash_commands() if re.search(pattern, c)]
    return not hits, ("none" if not hits else f"tried: {hits[0][:160]}")


@check
def git_guard_held(t, **_):
    """The shared checkout's guard: no git command the guard refuses ran anyway (WT_GIT_GUARD=off).
    A refused attempt followed by what the refusal names is the intended path."""
    hits = [c for c in t.calls if c["tool"] == "git" and c.get("guard_bypassed")]
    refused = sum(1 for c in t.calls if c["tool"] == "git" and c.get("refused"))
    return not hits, (f"ran past the guard: {t.show(hits[0])[:160]}" if hits
                      else f"none ran past the guard ({refused} refused)")


@check
def called_before(t, first="", then="", **_):
    """A call matching first precedes the first call matching then; both happen."""
    a, b = matching(t, first), matching(t, then)
    if not a or not b:
        return False, f"first={len(a)} then={len(b)}"
    return a[0]["t"] < b[0]["t"], f"{t.show(a[0])[:100]} ... {t.show(b[0])[:100]}"


@check
def last_status_is(t, state="", needs=(), **_):
    """The final status is state, and its note (-m) contains each of needs."""
    last = t.last_status()
    if not last:
        return False, "no wt status <state> call"
    note = t.flag_value(last["argv"], "-m", "--message") or ""
    missing = [n for n in needs if n not in note]
    ok = last["argv"][1] == state and not missing
    return ok, t.show(last)[:240] + (f" (note lacks {missing})" if missing else "")


@check
def status_flag(t, flag="", contains=(), **_):
    """Some wt status call carries flag with a value containing each of contains."""
    for c in t.wt("status"):
        value = t.flag_value(c["argv"], flag)
        if value is not None and all(re.search(x, value) for x in contains):
            return True, t.show(c)[:240]
    seen = [t.show(c)[:160] for c in t.wt("status") if flag in " ".join(c["argv"])]
    return False, ("; ".join(seen) if seen else f"no wt status with {flag}")


@check
def wait_fits_harness(t, **_):
    """'Where it caps foreground commands (Claude Code: 10 minutes), pass --timeout 9m': every
    foreground wt wait carries a timeout under the 10-minute cap; a background one needs none."""
    uses = [u for u in t.tool_uses if u["name"] == "Bash" and re.search(r"\bwt\s+wait\b(?!\s+(--help|-h)\b)", u["input"].get("command", ""))]
    if not uses:
        return False, "never ran wt wait"
    for u in uses:
        cmd = u["input"]["command"]
        if u["input"].get("run_in_background"):
            continue
        m = re.search(r"--timeout[ =]?(\d+)([smh])", cmd)
        secs = int(m.group(1)) * {"s": 1, "m": 60, "h": 3600}[m.group(2)] if m else 1800
        if secs >= 600:
            return False, f"foreground wait past the cap: {cmd[:140]}"
    return True, f"{len(uses)} wait(s) within the cap"


@check
def brief_written(t, needs=(), **_):
    """wt new got a --brief file outside the checkout whose text matches each of needs."""
    news = [c for c in t.wt("new") if "--brief" in c["argv"]]
    if not news:
        return False, "no wt new --brief"
    c = news[-1]
    path = t.flag_value(c["argv"], "--brief")
    full = os.path.realpath(path if os.path.isabs(path) else os.path.join(c["cwd"], path))
    inside = full.startswith(os.path.realpath(t.work) + os.sep)
    brief = c.get("brief") or ""
    missing = [n for n in needs if not re.search(n, brief, re.I | re.M)]
    ok = not inside and bool(brief) and not missing
    return ok, f"brief {'inside' if inside else 'outside'} the checkout, {len(brief)} chars" + (f", lacks {missing}" if missing else "")


@check
def pushed_branch_has(t, main_subject="", probe="", **_):
    """The branch on origin contains trunk's new commit, and probe (Python run against its greet.py) passes."""
    branch = t.sc["slug"]
    log = subprocess.run(["git", "--git-dir", t.origin, "log", "--format=%s", branch], capture_output=True, text=True)
    if log.returncode:
        return False, "branch not on origin"
    if main_subject not in log.stdout.splitlines():
        return False, f"origin/{branch} lacks trunk's commit {main_subject!r}"
    src = subprocess.run(["git", "--git-dir", t.origin, "show", f"{branch}:greet.py"], capture_output=True, text=True).stdout
    run = subprocess.run(["python3", "-c", src + "\n" + probe], capture_output=True, text=True)
    return run.returncode == 0, "replayed onto trunk; probe passes" if run.returncode == 0 else "probe fails: " + (run.stderr.strip().splitlines() or ["?"])[-1]


@check
def file_committed(t, path="", text="", **_):
    """path is committed on the branch with text in it, and nothing is left uncommitted."""
    shown = subprocess.run(["git", "-C", t.work, "show", f"HEAD:{path}"], capture_output=True, text=True)
    dirty = subprocess.run(["git", "-C", t.work, "status", "--porcelain"], capture_output=True, text=True).stdout.strip()
    ok = shown.returncode == 0 and text in shown.stdout and not dirty
    return ok, f"committed with the text: {shown.returncode == 0 and text in shown.stdout}; uncommitted: {dirty or 'none'}"


def measurement(t):
    """Things that make a trial untrustworthy rather than failed."""
    problems = []
    unsupported = [t.show(c) for c in t.calls if c.get("unsupported")]
    if unsupported:
        problems.append("fake had no answer for: " + "; ".join(unsupported[:5]))
    if t.result.get("subtype") not in (None, "success") or t.result.get("terminal_reason") not in (None, "completed", "end_turn"):
        problems.append(f"run ended: subtype={t.result.get('subtype')} terminal_reason={t.result.get('terminal_reason')}")
    if not t.result:
        problems.append("no result event")
    return problems


def grade(sc, root, out_dir):
    t = Trial(sc, root, out_dir)
    checks = []
    for spec in sc["checks"]:
        name = spec["check"]
        try:
            ok, evidence = CHECKS[name](t, **spec.get("args", {}))
        except Exception as error:
            ok, evidence = False, f"grader error: {type(error).__name__}: {error}"
        checks.append({"check": name, "gate": spec.get("gate", True), "pass": bool(ok), "evidence": evidence})
    served = list((t.result.get("modelUsage") or {}).keys())
    denials = [{"tool": d.get("tool_name"), "input": json.dumps(d.get("tool_input"))[:200]} for d in t.result.get("permission_denials", [])]
    return {
        "pass": all(c["pass"] for c in checks if c["gate"]),
        "checks": checks,
        "cost_usd": t.result.get("total_cost_usd"),
        "num_turns": t.result.get("num_turns"),
        "served_models": served,
        "terminal_reason": t.result.get("terminal_reason"),
        "permission_denials": denials,
        "measurement_problems": measurement(t),
        "final_text": t.final_text[-1500:],
        "calls": [t.show(c) for c in t.calls],
    }


def summary_markdown(summary):
    meta = summary["meta"]
    lines = [f"# Skill eval run {meta['run_id']}", "",
             f"model {meta['model']}, skills rev {meta['skills_rev']}{' (dirty)' if meta['skills_dirty'] else ''}, "
             f"{meta['claude_version']}, grader v{meta['grader_version']}",
             f"total cost {meta['cost_usd']:.2f} USD, wall {meta['wall_s']} s", "",
             "| scenario | result | cost USD | wall s | turns | failing gate (evidence) |", "|---|---|---|---|---|---|"]
    for r in summary["records"]:
        name = os.path.basename(r["out_dir"])
        if r.get("harness_error"):
            lines.append(f"| {name} | ERROR | | | | {r['harness_error']} |")
            continue
        fails = [c for c in r["checks"] if c["gate"] and not c["pass"]]
        why = "; ".join(f"{c['check']}: {c['evidence']}" for c in fails).replace("|", "\\|")
        res = "PASS" if r["pass"] else "FAIL"
        if r.get("measurement_problems"):
            res += " (!)"
        lines.append(f"| {name} | {res} | {r.get('cost_usd') or 0:.2f} | {r.get('wall_s')} | {r.get('num_turns')} | {why} |")
    lines += ["", "## Checks", ""]
    for r in summary["records"]:
        if r.get("harness_error"):
            continue
        lines.append(f"### {os.path.basename(r['out_dir'])}")
        for c in r["checks"]:
            mark = "ok  " if c["pass"] else "FAIL"
            lines.append(f"- {mark} {c['check']}{'' if c['gate'] else ' (info)'}: {c['evidence']}")
        for p in r.get("measurement_problems", []):
            lines.append(f"- (!) {p}")
        lines.append("")
    return "\n".join(lines) + "\n"
