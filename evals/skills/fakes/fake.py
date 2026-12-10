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
            finish(response.get("stdout", ""), response.get("exit", 0), response.get("stderr", ""), rule=index)


def row_json():
    return FAKE["rows"][current_row_name()]


# ---------------------------------------------------------------- wt
def wt():
    scripted(FAKE.get("wt", []))
    sub = ARGS[0] if ARGS else ""
    rest = ARGS[1:]
    if sub == "fleet":
        if not FAKE.get("rows"):
            finish("[]" if "--json" in rest else "no worktrees")
        row = row_json()
        if "--json" in rest:
            finish(json.dumps([row], indent=2))
        pr = row.get("pr") or {}
        finish(f"{row['slug']}  {row['work'].get('status')}  PR #{pr.get('number')} checks:{pr.get('checks')} bot:{(pr.get('review_bot') or {}).get('state')}")
    if sub == "status":
        if not rest:
            current = row_json()["work"].get("status") if FAKE.get("rows") else FAKE.get("status", "working")
            finish(f"states: working review needs-testing needs-human ready verified dropped\n{SLUG}: {current}")
        finish(f"✓ {SLUG} → {rest[0]}")
    if sub == "title":
        if not rest:
            finish(FAKE.get("title", SLUG.replace("-", " ")))
        finish(f"✓ {SLUG} title: {rest[0]}")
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
        if "--cancel" in rest:
            finish(f"✓ {SLUG} merge cancelled")
        finish(f"✓ {SLUG} armed: PR #{PR['number']} joins the merge queue when its checks pass")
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
        finish(f"no watches for {SLUG}" if not rest else "✓ " + " ".join(rest))
    if sub == "owed":
        finish(f"{SLUG}: owes nothing")
    if sub in ("ls", "list"):
        finish(f"{SLUG}  {os.environ.get('FAKE_WORK', '')}")
    if sub == "mark":
        finish(f"✓ {SLUG} marked: {' '.join(rest)}")
    if sub == "wake":
        finish(f"✓ wake armed for {SLUG}: {' '.join(rest)}")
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
        finish("[]" if "--json" in ARGS else "no pull requests match your search")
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
    if ARGS[:2] == ["auth", "status"]:
        finish("github.com\n  ✓ Logged in to github.com account eval-bot")
    finish("", 1, f"fake gh: unsupported command: gh {LINE}", unsupported=True)


def guide_publish():
    finish(FAKE.get("guide_url", "https://guides.example.test/g/7f3a"))


def remote_heads():
    out = subprocess.run([os.environ["FAKE_REAL_GIT"], "ls-remote", "--heads", "origin"], capture_output=True, text=True)
    return out.stdout


def git():
    pushing = "push" in ARGS
    before = remote_heads() if pushing else None
    result = subprocess.run([os.environ["FAKE_REAL_GIT"], *ARGS])
    extra = {"moved": remote_heads() != before} if pushing else {}
    if result.returncode == 0 and "push" in ARGS and FAKE.get("after_push"):
        # A new head: the bot has not reviewed it yet.
        def pushed(s):
            s["row"] = FAKE["after_push"]
        locked_state(pushed)
    log({"exit": result.returncode, "row": current_row_name(), **extra})
    sys.exit(result.returncode)


{"wt": wt, "gh": gh, "guide-publish": guide_publish, "git": git}[TOOL]()
