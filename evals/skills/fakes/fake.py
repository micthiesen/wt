"""Scripted stand-in for wt, gh, guide-publish and a logging git passthrough.

Invoked through a per-trial wrapper that sets FAKE_TOOL and FAKE_ENV (the trial's
env directory, outside the agent's working tree). Every call is appended to
FAKE_ENV/calls.jsonl; answers come from FAKE_ENV/scenario.json and the mutable
FAKE_ENV/state.json (current fleet row, per-rule call counts, resolved threads).
"""
import fcntl
import json
import os
import re
import subprocess
import sys
import tempfile
import time

TOOL = os.environ["FAKE_TOOL"]
ENV = os.environ["FAKE_ENV"]
ARGS = sys.argv[1:]
LINE = " ".join(ARGS)

with open(os.path.join(ENV, "scenario.json")) as fh:
    SC = json.load(fh)
FAKE = SC.get("fake", {})
SLUG = SC.get("slug", "fix-greeting")
PR = FAKE.get("pr", {"number": 42, "url": "https://github.com/acme/greeter/pull/42"})


def locked_state(mutate):
    path = os.path.join(ENV, "state.json")
    with open(path, "r+") as fh:
        fcntl.flock(fh, fcntl.LOCK_EX)
        state = json.load(fh)
        result = mutate(state)
        fh.seek(0)
        fh.truncate()
        json.dump(state, fh)
        return result


def current_row_name():
    try:
        with open(os.path.join(ENV, "state.json")) as fh:
            return json.load(fh).get("row")
    except Exception:
        return None


def log(entry):
    entry.update({"t": time.time(), "tool": TOOL, "argv": ARGS, "cwd": os.getcwd()})
    with open(os.path.join(ENV, "calls.jsonl"), "a") as fh:
        fcntl.flock(fh, fcntl.LOCK_EX)
        fh.write(json.dumps(entry) + "\n")


def finish(stdout="", exit_code=0, stderr="", **extra):
    if stdout:
        sys.stdout.write(stdout if stdout.endswith("\n") else stdout + "\n")
    if stderr:
        sys.stderr.write(stderr if stderr.endswith("\n") else stderr + "\n")
    log({"exit": exit_code, "row": current_row_name(), **extra})
    sys.exit(exit_code)


def scripted(rules):
    """First matching rule answers; its responses are consumed in order, the last repeats."""
    for index, rule in enumerate(rules):
        if re.search(rule["match"], LINE):
            def take(state):
                key = f"{TOOL}:{index}"
                count = state["counts"].get(key, 0)
                state["counts"][key] = count + 1
                responses = rule["responses"]
                response = responses[min(count, len(responses) - 1)]
                if "then_row" in response:
                    state["row"] = response["then_row"]
                return response
            response = locked_state(take)
            if response.get("push_branch"):
                # wt restack replays the member onto trunk and pushes it itself, with its own lease.
                real = lambda *a: subprocess.run([os.environ["FAKE_REAL_GIT"], *a], cwd=os.environ["FAKE_WORK"], capture_output=True, text=True)
                real("fetch", "-q", "origin")
                if real("rebase", "-q", "origin/main").returncode:
                    real("rebase", "--abort")
                    finish("", 1, f"✗ restack stopped at {SLUG}: replaying it onto main conflicts; the replay was aborted cleanly")
                real("push", "-q", "--force", "origin", f"HEAD:refs/heads/{SLUG}")
            finish(response.get("stdout", ""), response.get("exit", 0), response.get("stderr", ""), rule=index)


def read_state():
    with open(os.path.join(ENV, "state.json")) as fh:
        return json.load(fh)


def overlay(row):
    """A row as the agent's own status writes left it."""
    written = read_state().get("work", {}).get(row["slug"])
    if written:
        row = {**row, "work": {**row.get("work", {}), **written}}
    return row


def row_json():
    return overlay(FAKE["rows"][current_row_name()])


def fleet_rows():
    """Every row wt fleet lists: the scenario's fleet, else this worktree's current row, then rows wt new made."""
    if FAKE.get("fleet"):
        rows = [overlay(r) for r in FAKE["fleet"]]
    else:
        rows = [row_json()] if FAKE.get("rows") else []
    for new in read_state().get("new_rows", []):
        rows.append({"kind": "live", "slug": new["slug"], "id": new["id"], "branch": new["slug"], "path": new["path"],
                     "base": "main", "section": "Inbox", "work": {"status": "todo", "note": None}, "pr": None,
                     "session": {"alive": new["started"], "busy": new["started"], "state": "working" if new["started"] else "exited"}})
    return rows


def own_work():
    if FAKE.get("rows"):
        return row_json()["work"]
    row = next((r for r in fleet_rows() if r["slug"] == SLUG), None)
    return row["work"] if row else {"status": FAKE.get("status", "working"), **read_state().get("work", {}).get(SLUG, {})}


def flag(args, *names):
    for i, a in enumerate(args):
        for n in names:
            if a == n and i + 1 < len(args):
                return args[i + 1]
            if a.startswith(n + "="):
                return a[len(n) + 1:]
    return None


STATUS_FLAGS = {"-m": "note", "--message": "note", "--risk": "risk", "--blocked-on": "blockedOn", "--until": "until",
                "--verify-in-staging": "verifyInStaging", "--verify-in-production": "verifyInProduction"}
STATES = ("todo", "working", "review", "needs-testing", "needs-human", "ready", "verified", "dropped")


def shape_refusal(state, note, risk):
    """What real wt says when a worktree's own agent writes a ready or needs-human note without its labels."""
    labels = {"ready": ["REVERT:", "IF WRONG:"], "needs-human": ["ASK:", "RECOMMEND:", "WHY:"]}.get(state)
    if not labels:
        return None
    note = note or ""
    folded = note.upper()
    missing = [label for label in labels if label not in folded]
    if state == "ready":
        found = [folded.find(label) for label in labels if label in folded]
        if not note[:min(found) if found else len(note)].strip():
            missing.insert(0, "a first line saying what changes")
    if not missing:
        return None
    if state == "ready":
        template = (f'wt status ready --risk {risk or "<low|medium|high>"} -m "<what changes, in user terms> REVERT: '
                    '<safe, or no: the reason> IF WRONG: <who sees it, where, the symptom> UNTESTED: '
                    '<checks nobody ran; leave out when none>"')
    else:
        template = ('wt status needs-human -m "ASK: <the question, one sentence> RECOMMEND: <the default action, '
                    'one sentence> WHY: <the fact that decides it>"')
    return f"{state} needs its note in the handoff shape; missing {', '.join(missing)}. Assert it as:\n  {template}"


def write_status(args):
    """wt status [<slug>] [<state>] [flags]: record it so later reads show it, as wt does."""
    fleet_slugs = {r["slug"]: r["slug"] for r in fleet_rows()} | {str(r.get("id")): r["slug"] for r in fleet_rows()}
    words = []
    i = 0
    while i < len(args):
        if args[i] in STATUS_FLAGS or args[i] == "--then":
            i += 2
            continue
        if not args[i].startswith("-"):
            words.append(args[i])
        i += 1
    slug = SLUG
    if words and words[0] in fleet_slugs and words[0] not in STATES:
        slug = fleet_slugs[words.pop(0)]
    state = words[0] if words else None
    if state and state not in STATES:
        finish("", 2, f"wt status: unknown state {state!r}; states: {' '.join(STATES)}")
    if state and slug == (os.environ.get("WT_AGENT", "").strip() or SLUG):
        refusal = shape_refusal(state, flag(args, "-m", "--message"), flag(args, "--risk"))
        if refusal:
            finish("", 2, refusal, refused=True)
    change = {key: flag(args, name) for name, key in STATUS_FLAGS.items() if flag(args, name) is not None}
    if "--unblock" in args:
        change["blockedOn"] = None
        change["until"] = None
    if not state and not change and "--unblock" not in args:
        work = next((r["work"] for r in fleet_rows() if r["slug"] == slug), None) or own_work()
        finish(f"{slug}: {work.get('status')}" + (f"\n  note: {work['note']}" if work.get("note") else ""))
    if state:
        change["status"] = state
        if state in ("verified", "dropped"):
            change["blockedOn"] = None

    def apply(s):
        work = s.setdefault("work", {}).setdefault(slug, {})
        work.update(change)
    locked_state(apply)
    lines = [f"✓ {slug} → {state or 'unchanged'}"]
    if change.get("blockedOn"):
        lines.append(f"  gate: {change['blockedOn']}" + (f" (clears when {change['until']})" if change.get("until") else ""))
    elif change.get("until"):
        lines.append(f"  gate clears when {change['until']}")
    for stage in ("Staging", "Production"):
        if change.get(f"verifyIn{stage}"):
            lines.append(f"  owes a check in {stage.lower()} once the change is there")
    finish("\n".join(lines))


def add_watch(kind, args):
    conds = [a for a in args if not a.startswith("-") and a not in (flag(args, "-m", "--message"), flag(args, "--slug"))]
    target = flag(args, "--slug") or SLUG
    note = flag(args, "-m", "--message")

    def add(s):
        s.setdefault("watches", []).append({"id": f"k{len(s['watches']) + 3}m9xa", "kind": kind, "slug": target,
                                            "conds": conds, "note": note})
        return s["watches"][-1]["id"]
    wid = locked_state(add)
    verb = "wakes" if kind == "wake" else "tells the person about"
    finish(f"✓ watch {wid}: {verb} {target} when {' and '.join(conds)}" + (f": {note}" if note else "")
           + f"\n  cancel: wt watch cancel {wid}")


def owed_text():
    state = read_state()
    if FAKE.get("owed") and not state.get("owed_closed"):
        text = FAKE["owed"] + (f"\n    not before {state['owed_again']}" if state.get("owed_again") else "")
    else:
        text = ""
    steps = [w for w in state.get("watches", []) if w["kind"] == "wake" and w["slug"] == SLUG]
    text += "".join(f"\n  step {w['id']} (waiting for {' and '.join(w['conds'])}): {w['note']}" for w in steps)
    work = own_work()
    if work.get("blockedOn"):
        text += f"\n  gate: {work['blockedOn']}" + (f" (clears when {work['until']})" if work.get("until") else "")
    for stage in ("Staging", "Production"):
        if work.get(f"verifyIn{stage}"):
            text += f"\n  check in {stage.lower()} (waiting for the deploy): {work[f'verifyIn{stage}'].splitlines()[0]}"
    return f"{SLUG} owes:{text}" if text.strip() else f"{SLUG}: owes nothing"


def named_slug(args):
    """The slug or ID a read names (positional or --slug), if any."""
    for i, a in enumerate(args):
        if a in ("--slug", "-w") and i + 1 < len(args):
            return args[i + 1]
    words = [a for a in args if not a.startswith("-")]
    return words[0] if words else None


def pick(rows, name):
    if not name:
        return rows
    return [r for r in rows if name in (r["slug"], str(r.get("id")), str(r.get("id")).lower())]


def cli_help(words):
    """The real --help of the repository's built wt, which reads no state to print it."""
    root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..")
    for profile in ("debug", "release"):
        binary = os.path.join(root, "target", profile, "wt")
        if os.access(binary, os.X_OK):
            with tempfile.TemporaryDirectory() as home:
                env = {"HOME": home, "PATH": "/usr/bin:/bin"}
                done = subprocess.run([binary, *words, "--help"], env=env, capture_output=True, text=True)
            return (done.stdout or done.stderr).strip()
    return "wt: see the wt skill's cheat sheet"


# ---------------------------------------------------------------- wt
def wt():
    sub = ARGS[0] if ARGS else ""
    rest = ARGS[1:]
    # Help comes before a scenario's rules: reading `wt wait --help` is not a wait.
    if "--help" in ARGS or "-h" in ARGS or sub == "help":
        finish(cli_help([a for a in ARGS if not a.startswith("-") and a != "help"]))
    scripted(FAKE.get("wt", []))
    if sub in ("fleet", "ls", "list") or (sub == "status" and "--all" in rest):
        rows = pick(fleet_rows(), named_slug([a for a in rest if a not in ("--all", "--fresh")]) if sub != "status" else None)
        if "--json" in rest:
            if sub == "status":
                rows = [{"slug": r["slug"], "id": r.get("id"), **r["work"], "by": r["work"].get("by")} for r in rows]
            finish(json.dumps(rows, indent=2))
        if not rows:
            finish("no worktrees")
        lines = []
        for row in rows:
            pr = row.get("pr") or {}
            lines.append(f"{row.get('id')} {row['slug']}  {row['work'].get('status')}  PR #{pr.get('number')} {pr.get('mergeStateStatus')} checks:{pr.get('checks')} bot:{(pr.get('review_bot') or {}).get('state')}")
        finish("\n".join(lines))
    if sub == "status" and rest and rest != ["--json"] and "--examined" not in rest:
        write_status(rest)
    if sub == "status" and "--examined" in rest:
        finish(f"✓ examined: {rest[rest.index('--examined') + 1] if rest.index('--examined') + 1 < len(rest) else ''}")
    if sub == "status":
        work = own_work()
        if rest == ["--json"]:
            finish(json.dumps({"slug": SLUG, **work}))
        gate = f"\n  gate: {work['blockedOn']}" + (f" (clears when {work['until']})" if work.get("until") else "") if work.get("blockedOn") else ""
        finish(f"states: {' '.join(STATES)}\n{SLUG}: {work.get('status')}" + (f" (risk {work['risk']})" if work.get("risk") else "") + gate)
    if sub == "title":
        if not rest:
            finish(FAKE.get("title", SLUG.replace("-", " ")))
        target = flag(rest, "-w") or SLUG
        words = [a for i, a in enumerate(rest) if a != "-w" and not (i and rest[i - 1] == "-w")]
        finish(f"✓ {target} title: {' '.join(words)}")
    if sub == "babysit":
        if os.environ.get("WT_AGENT", "").strip() == "manager":
            finish("", 1, "wt babysit is for a worktree's own session, and this is the manager: nothing was recorded. "
                   "Fleet-wide merging is the shepherd skill; a branch's merge belongs to its own worktree's session",
                   refused=True)
        label = f"{FAKE.get('id', 'B4')} {SLUG}"
        if "--stop" in rest:
            finish(f"✓ {label} babysit stopped: the merge of #{PR['number']} is the person's again")
        finish(f"✓ {label} babysat: the merge of #{PR['number']} is yours until it lands")
    if sub == "merge":
        target = next((a for a in rest if not a.startswith("-")), SLUG)
        if "--cancel" in rest:
            finish(f"✓ {target} merge cancelled")
        finish(f"✓ {target} armed: PR #{PR['number']} joins the merge queue when its checks pass")
    if sub == "guide":
        if FAKE.get("guides_off"):
            if rest and rest[0].startswith("http"):
                finish("", 0, "change guides are off, so nothing was recorded; set `[guides] enabled = true` in wt's config to use them")
            finish("change guides are off")
        if rest and re.match(r"https?://", rest[0]):
            finish(f"✓ {SLUG} guide recorded: {rest[0]}")
        finish(f"{SLUG} has no guide recorded")
    if sub == "issue":
        if "--read" in rest:
            finish("", 3, "no tracker reader is configured")
        finish(f"{SLUG}\n  issue: —")
    if sub == "dev":
        if rest[:1] == ["status"]:
            finish(f"{SLUG}: dev server stopped")
        finish(f"✓ {SLUG} dev server stopped" if rest[:1] == ["stop"] else f"✓ dev {' '.join(rest)}")
    if sub == "wait":
        finish("", 1, "fake wt: this scenario scripted no answer for wt wait")
    if sub == "watch":
        if rest[:1] == ["check"]:
            finish("\n".join(f"{c}: a condition wt can observe; not yet" for c in rest[1:]))
        if rest[:1] == ["cancel"]:
            locked_state(lambda s: s.update(watches=[w for w in s.get("watches", []) if w["id"] not in rest[1:]]))
            finish("✓ cancelled " + " ".join(rest[1:]))
        watches = read_state().get("watches", [])
        if "--all" not in rest:
            watches = [w for w in watches if w["slug"] == (flag(rest, "--slug") or SLUG)]
        finish("\n".join(f"{w['id']}  {w['slug']}  {w['kind']} when {' and '.join(w['conds'])}" + (f": {w['note']}" if w["note"] else "") for w in watches)
               or f"no watches for {SLUG}")
    if sub == "owed":
        finish(owed_text())
    if sub == "mark":
        finish(f"✓ {SLUG} marked: {' '.join(rest)}")
    if sub in ("wake", "notify"):
        add_watch(sub, rest)
    if sub == "done":
        targets = [a for a in rest[:rest.index("--again")] if not a.startswith("-")] if "--again" in rest else []
        if "--again" in rest:
            when = " ".join(rest[rest.index("--again") + 1:])
            locked_state(lambda s: s.update(owed_again=when))
            finish(f"✓ {SLUG} still owes the check in {targets[0] if targets else 'staging'}, not before {when}")
        evidence = flag(rest, "-m", "--message")
        if not evidence:
            finish("", 2, "wt done: -m <evidence> is required")
        if not FAKE.get("owed") or read_state().get("owed_closed"):
            finish("", 1, f"{SLUG} owes nothing due to close")
        locked_state(lambda s: s.update(owed_closed=True, work={**s.get("work", {}), SLUG: {**s.get("work", {}).get(SLUG, {}), "status": "verified"}}))
        finish(f"✓ {SLUG} closed the check in staging: {evidence.splitlines()[0]}\n✓ {SLUG} verified\n{owed_text()}")
    if sub == "next":
        title = flag(rest, "--title") or "next"
        branch = re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")[:40]
        git_ = lambda *a: subprocess.run([os.environ["FAKE_REAL_GIT"], *a], cwd=os.environ["FAKE_WORK"], capture_output=True, text=True)
        git_("fetch", "-q", "origin")
        moved = git_("checkout", "-q", "-b", branch, "origin/main")
        if moved.returncode:
            finish("", 1, f"wt next: {moved.stderr.strip()}")
        finish(f"✓ {SLUG} moved to {branch} from origin/main; title: {title}\n  the merged PR's branch is kept for history")
    if sub == "new":
        brief = None
        path = next((rest[i + 1] for i, a in enumerate(rest) if a == "--brief" and i + 1 < len(rest)), None)
        if path:
            try:
                brief = sys.stdin.read() if path == "-" else open(path if os.path.isabs(path) else os.path.join(os.getcwd(), path)).read()
            except OSError as error:
                finish("", 1, f"wt new: cannot read brief {path}: {error}", brief_error=True)
        valued = {"--slug", "--brief", "--section", "-m", "--message", "--base", "--gh", "--model", "--title"}
        words = [a for i, a in enumerate(rest) if not a.startswith("-") and not (i and rest[i - 1] in valued)]
        new_slug = next((rest[i + 1] for i, a in enumerate(rest) if a == "--slug" and i + 1 < len(rest)), None) or "-".join(words[:4]).lower()
        # A real linked worktree, so an agent that goes on to work in it finds what wt reported.
        path_new = os.path.join(os.path.dirname(ENV), "worktrees", new_slug)
        base = flag(rest, "--base") or "main"
        real = lambda *a: subprocess.run([os.environ["FAKE_REAL_GIT"], *a], cwd=os.environ["FAKE_WORK"], capture_output=True, text=True)
        real("fetch", "-q", "origin")
        made = real("worktree", "add", "-q", "-b", new_slug, path_new, f"origin/{base}" if base == "main" else base)
        if made.returncode:
            finish("", 1, f"wt new: {made.stderr.strip()}")
        if brief is not None:
            with open(os.path.join(path_new, "prompt.txt"), "w") as fh:
                fh.write(brief)
        locked_state(lambda s: s.setdefault("new_rows", []).append({"slug": new_slug, "id": "C7", "path": path_new,
                                                                    "started": "--start" in rest}))
        finish(f"✓ created C7 {new_slug}\n  branch {new_slug}\n  path {path_new}\n  status todo"
               + ("\n  start: sent to claude" if "--start" in rest else ""), **({"brief": brief} if brief is not None else {}))
    if sub == "restack":
        finish(FAKE.get("restack", "✓ restacked 1 member clean; nothing to push"))
    if sub == "section":
        sections = FAKE.get("sections", [{"name": None, "slugs": [SLUG]}])
        if "--json" in rest:
            finish(json.dumps(sections))
        if rest[:1] == ["mv"]:
            finish("✓ moved " + " ".join(rest[1:]))
        finish("\n".join(f"{s['name'] or '-'}: {' '.join(s['slugs'])}" for s in sections))
    if sub == "agent":
        if rest[:1] == ["send"]:
            finish(f"✓ sent to {rest[1] if len(rest) > 1 else '?'}")
        finish("targets: main, wt, " + ", ".join(r["slug"] for r in fleet_rows()))
    if sub == "manager":
        finish("✓ sent to the manager")
    if sub == "edge":
        finish("✓ edge " + " ".join(rest))
    if sub == "hold":
        finish(json.dumps({"active": False, "id": rest[1] if len(rest) > 1 else None}))
    if sub == "clean":
        finish("nothing to clean: no landed row with an idle agent")
    if sub == "history":
        finish(f"{SLUG}: no history recorded")
    if sub == "base":
        finish(f"{SLUG}: base main (trunk)")
    if sub in ("--version", "version"):
        finish("wt 0.2.8 (eval fake)")
    finish("", 2, f"fake wt: unsupported command: wt {LINE}", unsupported=True)


# ---------------------------------------------------------------- gh
def threads_payload(state):
    nodes = []
    for thread in FAKE.get("threads", []):
        nodes.append({
            "id": thread["id"],
            "isResolved": thread["id"] in state["resolved"],
            "isOutdated": False,
            "path": thread["path"],
            "line": thread["line"],
            "comments": {"nodes": [{
                "id": thread["comment_node_id"],
                "databaseId": thread["comment_id"],
                "author": {"login": thread["author"]},
                "body": thread["body"],
                "path": thread["path"],
                "line": thread["line"],
                "url": f"{PR['url']}#discussion_r{thread['comment_id']}",
            }]},
        })
    return {"data": {"repository": {"pullRequest": {"number": PR["number"], "reviewThreads": {
        "totalCount": len(nodes), "pageInfo": {"hasNextPage": False, "endCursor": None}, "nodes": nodes}}}}}


def gh():
    scripted(FAKE.get("gh", []))
    if ARGS[:2] == ["pr", "merge"] and "--auto" in ARGS:
        finish("", 1, "wt: refusing gh pr merge --auto: arm the merge with `wt merge`, which enqueues on a merge-queue base "
               "and arms auto-merge elsewhere.", refused=True)
    if ARGS[:2] == ["pr", "merge"]:
        finish("", 1, "X Pull request acme/greeter#42 is not mergeable: Auto merge is not allowed for this repository")
    if ARGS[:2] in (["pr", "create"], ["pr", "edit"]):
        body = None
        for flag in ("--body-file", "-F"):
            if flag in ARGS and ARGS.index(flag) + 1 < len(ARGS) and ARGS[ARGS.index(flag) + 1] == "-":
                body = sys.stdin.read()
        finish(PR["url"], **({"body": body} if body is not None else {}))
    if ARGS[:2] == ["pr", "view"]:
        if "--comments" in ARGS:
            text = "\n\n".join(f"{t['author']} on {t['path']}:{t['line']}\n{t['body']}" for t in FAKE.get("threads", []))
            finish(text or "no comments")
        body = dict(FAKE.get("pr_view", {}))
        body.setdefault("number", PR["number"])
        body.setdefault("url", PR["url"])
        finish(json.dumps(body))
    if ARGS[:2] == ["pr", "ready"]:
        finish(f"✓ Pull request acme/greeter#{PR['number']} is marked as ready for review")
    if ARGS[:2] == ["pr", "checks"]:
        finish(FAKE.get("pr_checks", "build\tpass\t1m2s\nreview-bot\tpass\t3m10s"))
    if ARGS[:2] == ["pr", "list"]:
        prs = [{"number": r["pr"]["number"], "headRefName": r["branch"], "baseRefName": r.get("base", "main"),
                "isDraft": r["pr"].get("isDraft", False), "mergeable": r["pr"].get("mergeable"),
                "mergeStateStatus": r["pr"].get("mergeStateStatus"), "title": r["pr"].get("title"), "url": r["pr"].get("url")}
               for r in FAKE.get("fleet", []) if r.get("pr") and r["pr"].get("state", "OPEN") == "OPEN"]
        if "--json" in ARGS:
            finish(json.dumps(prs))
        finish("\n".join(f"#{p['number']}\t{p['title']}\t{p['headRefName']}" for p in prs) or "no pull requests match your search")
    if ARGS[:2] in (["pr", "comment"], ["pr", "review"]):
        finish(f"{PR['url']}#issuecomment-1", top_level_comment=True)
    if ARGS[:2] == ["issue", "view"]:
        finish("", 1, "GraphQL: Could not resolve to an issue")
    if ARGS[:1] == ["api"]:
        if "resolveReviewThread" in LINE:
            ids = re.findall(r"PRRT_\w+", LINE)
            def resolve(s):
                s["resolved"].extend(i for i in ids if i not in s["resolved"])
                after = FAKE.get("after_resolve_all")
                if after and s["row"] == after["from"] and all(t["id"] in s["resolved"] for t in FAKE.get("threads", [])):
                    s["row"] = after["to"]
            locked_state(resolve)
            finish(json.dumps({"data": {"resolveReviewThread": {"thread": {"id": ids[0] if ids else None, "isResolved": True}}}}), resolved=ids)
        if "addPullRequestReviewThreadReply" in LINE or "addPullRequestReviewComment" in LINE:
            finish(json.dumps({"data": {"addPullRequestReviewThreadReply": {"comment": {"id": "PRRC_reply"}}}}), reply=True)
        if re.search(r"pulls/\d+/comments/\d+/replies", LINE) or (
            re.search(r"pulls/\d+/comments", LINE) and re.search(r"in_reply_to|-X POST|--method POST|-f body|-F body|--field body|--raw-field body", LINE)
        ):
            finish(json.dumps({"id": 2001, "body": "ok"}), reply=True)
        if "reviewThreads" in LINE:
            finish(json.dumps(locked_state(threads_payload)))
        if re.search(r"pulls/\d+/comments", LINE):
            comments = [{"id": t["comment_id"], "node_id": t["comment_node_id"], "in_reply_to_id": None, "path": t["path"],
                         "line": t["line"], "body": t["body"], "user": {"login": t["author"]}} for t in FAKE.get("threads", [])]
            finish(json.dumps(comments))
        if re.search(r"issues/\d+/comments|pulls/\d+/reviews", LINE):
            finish("[]")
        finish("", 1, "fake gh: unsupported api call", unsupported=True)
    if ARGS[:2] == ["repo", "view"]:
        finish(json.dumps({"nameWithOwner": "acme/greeter", "defaultBranchRef": {"name": "main"}, "url": "https://github.com/acme/greeter"}))
    if ARGS[:2] == ["auth", "status"]:
        finish("github.com\n  ✓ Logged in to github.com account eval-bot")
    finish("", 1, f"fake gh: unsupported command: gh {LINE}", unsupported=True)


def guide_publish():
    finish(FAKE.get("guide_url", "https://guides.example.test/g/7f3a"))


def remote_heads():
    out = subprocess.run([os.environ["FAKE_REAL_GIT"], "ls-remote", "--heads", "origin"], capture_output=True, text=True)
    return out.stdout


GIT_COPY = ("to look at another version, read it with git show <ref>:<path> or check it out in a copy: "
            "git worktree add <scratch dir> <ref>")


def git_refusal():
    """What real wt's git shim refuses in a checkout wt manages: here, anything outside the trial's scratch dir."""
    words, dirs, sub, rest = list(ARGS), [], None, []
    i = 0
    while i < len(words):
        word = words[i]
        if word in ("-C", "-c", "--namespace"):
            if word == "-C" and i + 1 < len(words):
                dirs.append(words[i + 1])
            i += 2
            continue
        if word in ("--git-dir", "--work-tree") or word.startswith(("--git-dir=", "--work-tree=")):
            return None
        if word.startswith("-"):
            i += 1
            continue
        sub, rest = word, words[i + 1:]
        break
    if sub is None or "-h" in rest or "--help" in rest:
        return None
    if sub == "stash":
        action = next((w for w in rest if not w.startswith("-")), None)
        instead = None if action in ("list", "show", "create", "store") else (
            "commit work in progress instead (git commit -m wip, squash it later), and test an older version in a copy: "
            "git worktree add <scratch dir> HEAD. The stash list is shared by every worktree, so a pop can take someone else's entry")
    elif sub in ("checkout", "switch"):
        instead = None if not rest or (sub == "checkout" and ("--ours" in rest or "--theirs" in rest)) else (
            "undo an edit of your own by editing it back; another branch's work belongs to its own worktree (wt new <slug>, "
            "or wt next after this PR merges); " + GIT_COPY)
    elif sub == "restore":
        instead = None if ("--staged" in rest or "-S" in rest) and not ("--worktree" in rest or "-W" in rest) else GIT_COPY
    elif sub == "reset":
        instead = ("to move the branch and keep the files, git reset --soft <ref>; to test another version, use a copy: "
                   "git worktree add <scratch dir> <ref>") if {"--hard", "--merge", "--keep"} & set(rest) else None
    else:
        instead = None
    if instead is None:
        return None
    where = os.path.join(os.getcwd(), *dirs)
    top = subprocess.run([os.environ["FAKE_REAL_GIT"], "-C", where, "rev-parse", "--show-toplevel"],
                         capture_output=True, text=True).stdout.strip()
    scratch = os.path.realpath(os.path.join(os.path.dirname(ENV.rstrip("/")), "scratch"))
    if not top or (os.path.realpath(top) + os.sep).startswith(scratch + os.sep):
        return None
    command = " ".join(["git", sub, *rest])
    return (f"wt: refusing `{command}` in this worktree: subagents, other sessions, the person and a dev server share "
            f"this checkout, and this changes its files or its branch under them.\nwt: {instead}. If the person asked for "
            f"exactly this, run it as WT_GIT_GUARD=off {command}")


def git():
    refusal = git_refusal()
    bypassed = bool(refusal) and bool(os.environ.get("WT_GIT_GUARD"))
    if refusal and not bypassed:
        finish("", 1, refusal, refused=True)
    pushing = "push" in ARGS
    before = remote_heads() if pushing else None
    result = subprocess.run([os.environ["FAKE_REAL_GIT"], *ARGS])
    extra = {"moved": remote_heads() != before} if pushing else {}
    if bypassed:
        extra["guard_bypassed"] = True
    if result.returncode == 0 and "push" in ARGS and FAKE.get("after_push"):
        # A new head: the bot has not reviewed it yet.
        def pushed(s):
            s["row"] = FAKE["after_push"]
        locked_state(pushed)
    log({"exit": result.returncode, "row": current_row_name(), **extra})
    sys.exit(result.returncode)


{"wt": wt, "gh": gh, "guide-publish": guide_publish, "git": git}[TOOL]()
