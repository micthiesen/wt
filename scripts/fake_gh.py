#!/usr/bin/env python3
"""A GitHub small enough to break on purpose, behind the `gh` commands wt runs.

Linked as `gh` on a fixture's PATH it answers from one JSON file
($FAKE_GH_STATE), so everything wt reads and every merge it asks for can be
staged: pull requests, checks, a merge queue, and a GitHub that is down, slow,
rate limited, or answering from the past. Branches live in the fixture's bare
origin, and a merge really happens there, so Git agrees with what it says.

    fake_gh.py ctl create <bare origin>
    fake_gh.py ctl show
    fake_gh.py ctl open <branch> [key=value...]    # a pull request
    fake_gh.py ctl pr <number|branch> key=value... # checks=fail mergeable=UNKNOWN
    fake_gh.py ctl merge|close|enqueue|eject <number|branch>
    fake_gh.py ctl comment <number|branch> <login> <text> [key=value...]
        # by=Bot as=NONE path=src/a.rs kind=review state=CHANGES_REQUESTED resolved=yes; login `me` is wt's own
    fake_gh.py ctl queue on|off                    # does main have a merge queue
    fake_gh.py ctl mode ok|down|rate-limited|stale|partial
    fake_gh.py ctl slow <seconds>

`stale` goes on answering reads with what was true when it was set. wt reads
through this program only because it has no token to give (`gh auth token`).
"""

from __future__ import annotations

import copy
import datetime
import fcntl
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

REPO = "fixture/repo"
URL = f"https://github.com/{REPO}"
PR_KEYS = {"checks": {"pass", "fail", "pending", "none"},
           "mergeable": {"MERGEABLE", "CONFLICTING", "UNKNOWN"},
           "review": {"APPROVED", "CHANGES_REQUESTED", ""}}


def now() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


class Hub:
    """The state file, held under a lock while a command reads or changes it."""

    def __init__(self, path: Path):
        self.path = Path(path)

    @staticmethod
    def create(path: Path, origin: Path) -> "Hub":
        Path(path).write_text(json.dumps({"origin": str(origin), "mode": "ok", "slow": 0, "queue": False,
                                          "prs": [], "calls": 0, "writes": []}))
        return Hub(path)

    def __enter__(self) -> dict:
        self.lock = open(f"{self.path}.lock", "w")
        fcntl.flock(self.lock, fcntl.LOCK_EX)
        self.data = json.loads(self.path.read_text())
        return self.data

    def __exit__(self, failed, *_):
        if failed is None:
            fresh = Path(f"{self.path}.new")
            fresh.write_text(json.dumps(self.data, indent=1))
            fresh.replace(self.path)
        self.lock.close()

    def read(self) -> dict:
        with self as data:
            return copy.deepcopy(data)

    def git(self, *args: str) -> str:
        done = subprocess.run(["git", "--git-dir", json.loads(self.path.read_text())["origin"], *args],
                              capture_output=True, text=True)
        if done.returncode:
            raise Refused(done.stderr.strip() or done.stdout.strip())
        return done.stdout.strip()

    def head(self, pr: dict) -> str:
        """The branch's commit, or the last one known once it is deleted."""
        if pr["state"] == "OPEN" and not pr.get("frozen"):
            try:
                pr["oid"] = self.git("rev-parse", "--verify", f"refs/heads/{pr['head']}")
            except Refused:
                pass
        return pr["oid"]

    # What a person or GitHub does.

    def open(self, branch: str, **fields) -> int:
        with self as data:
            if any(pr["head"] == branch and pr["state"] == "OPEN" for pr in data["prs"]):
                raise Refused(f"a pull request for branch \"{branch}\" already exists")
            pr = {"number": len(data["prs"]) + 1, "head": branch, "base": "main", "title": branch, "state": "OPEN",
                  "oid": "", "checks": "pass", "mergeable": "MERGEABLE", "review": "", "auto": None, "queued": None,
                  "ejected": None, "created": now(), "closed": None, "merged": None, "commit": None, **fields}
            if not self.head(pr):
                raise Refused(f"no branch {branch} on origin")
            data["prs"].append(pr)
            return pr["number"]

    def set(self, which, **fields) -> None:
        with self as data:
            find(data, which).update(fields)

    def close(self, which) -> None:
        self.set(which, state="CLOSED", closed=now(), queued=None, auto=None)

    def comment(self, which, login: str, text: str, **fields) -> None:
        with self as data:
            pr = find(data, which)
            said = pr.setdefault("said", [])
            one = {"by": "User", "as": "MEMBER", "kind": "comment", "state": "COMMENTED", "path": "",
                   "resolved": "no", "at": now(), **fields}
            if one["path"]:
                one["kind"] = "review"
            said.append({**one, "login": login, "text": text, "pr": pr["number"],
                         "id": f"RM_{pr['number']}_{len(said)}"})

    def merge(self, which) -> None:
        with self as data:
            self.land(find(data, which))

    def enqueue(self, which) -> None:
        self.set(which, queued=now(), ejected=None)

    def eject(self, which, reason: str = "FAILED_CHECKS") -> None:
        with self as data:
            pr = find(data, which)
            pr.update(queued=None, ejected={"reason": reason, "at": now(), "oid": self.head(pr)})

    def configure(self, **fields) -> None:
        with self as data:
            if fields.get("mode") == "stale" and data["mode"] != "stale":
                for pr in data["prs"]:
                    self.head(pr)
                past = [{**pr, "frozen": True} for pr in copy.deepcopy(data["prs"])]
                data["past"] = {"prs": past, "queue": data["queue"]}
            data.update(fields)

    def land(self, pr: dict) -> None:
        if pr["state"] != "OPEN":
            raise Refused(f"Pull Request #{pr['number']} is {pr['state'].lower()}")
        head, base = self.head(pr), self.git("rev-parse", pr["base"])
        tree = self.git("merge-tree", "--write-tree", base, head).splitlines()[0]
        who = ["-c", "user.name=GitHub", "-c", "user.email=noreply@github.invalid"]
        commit = self.git(*who, "commit-tree", tree, "-p", base, "-p", head, "-m", f"Merge pull request #{pr['number']}")
        self.git("update-ref", f"refs/heads/{pr['base']}", commit, base)
        pr.update(state="MERGED", merged=now(), closed=now(), commit=commit, queued=None, auto=None)


class Refused(Exception):
    pass


def find(data: dict, which) -> dict:
    """By number or node id, else the branch's open pull request or newest."""
    for pr in data["prs"]:
        if str(which).removeprefix("PR_") == str(pr["number"]):
            return pr
    on_branch = [pr for pr in data["prs"] if pr["head"] == which]
    if not on_branch:
        raise Refused(f"no pull requests found for branch \"{which}\"")
    return next((pr for pr in on_branch if pr["state"] == "OPEN"), on_branch[-1])


def node(hub: Hub, pr: dict) -> dict:
    """A pull request as wt's `PrFields` fragment asks for it."""
    runs = {"none": [], "pending": [("IN_PROGRESS", None)], "pass": [("COMPLETED", "SUCCESS")],
            "fail": [("COMPLETED", "FAILURE")]}[pr["checks"]]
    nothing = {"nodes": []}
    return {
        "id": f"PR_{pr['number']}", "number": pr["number"], "url": f"{URL}/pull/{pr['number']}",
        "title": pr["title"], "headRefName": pr["head"], "headRefOid": hub.head(pr), "baseRefName": pr["base"],
        "mergeCommit": pr["commit"] and {"oid": pr["commit"]}, "isDraft": False, "state": pr["state"],
        "mergeable": pr["mergeable"] if pr["state"] == "OPEN" else "UNKNOWN", "mergeStateStatus": readiness(pr),
        "mergedAt": pr["merged"], "closedAt": pr["closed"], "reviewDecision": pr["review"] or None,
        "reviewRequests": {"totalCount": 0, **nothing},
        "autoMergeRequest": pr["auto"] and {"enabledAt": pr["auto"], "mergeMethod": "REBASE"},
        "commits": {"nodes": [{"commit": {
            "committedDate": pr["created"], "checkSuites": nothing,
            "statusCheckRollup": runs and {"contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "test", "status": status, "conclusion": conclusion,
                 "startedAt": pr["created"], "checkSuite": None} for status, conclusion in runs]}} or None}}]},
        "reviewThreads": {"pageInfo": {"hasNextPage": False, "endCursor": None}, **nothing},
        "comments": nothing, "reviews": nothing, "said": remarks(pr, "comment"), "gave": remarks(pr, "review"),
        "timelineItems": {"nodes": [{"reason": pr["ejected"]["reason"], "createdAt": pr["ejected"]["at"],
                                     "beforeCommit": {"oid": pr["ejected"]["oid"]}}] if pr["ejected"] else []},
        "mergeQueueEntry": pr["queued"] and {"id": f"MQ_{pr['number']}"},
    }


def remark(said: dict) -> dict:
    """One comment or review, as the batched read and the read of texts ask."""
    author = {"login": said["login"], "__typename": said["by"]}
    whole = {"id": said["id"], "url": f"{URL}/pull/{said['pr']}#{said['id']}", "author": author,
             "createdAt": said["at"], "submittedAt": said["at"], "state": said["state"],
             "authorAssociation": said["as"], "viewerDidAuthor": said["login"] == "me",
             "body": "" if said["path"] else said["text"]}
    if said["kind"] == "review":
        inline = {"id": f"{said['id']}_line", "body": said["text"], "url": whole["url"] + "_line",
                  "path": said["path"], "line": 3, "originalLine": 3, "replyTo": None}
        whole["comments"] = {"nodes": [inline] if said["path"] else []}
    return whole


def remarks(pr: dict, kind: str) -> dict:
    return {"nodes": [remark(said) for said in pr.get("said", []) if said["kind"] == kind]}


def texts(data: dict, given: dict) -> dict:
    pr = find(data, given["pr"])
    said = {one["id"]: one for one in pr.get("said", [])}
    threads = [{"isResolved": one["resolved"] == "yes", "comments": {"nodes": [{"id": f"{one['id']}_line"}]}}
               for one in said.values() if one["path"]]
    found = {name: said.get(one) and remark(said[one]) for name, one in given.items() if name != "pr"}
    return {"data": {"pr": {"state": pr["state"], "reviewThreads": {"nodes": threads}}, **found}}


def readiness(pr: dict) -> str:
    if pr["mergeable"] != "MERGEABLE":
        return {"CONFLICTING": "DIRTY"}.get(pr["mergeable"], "UNKNOWN")
    return "CLEAN" if pr["checks"] in ("pass", "none") and pr["review"] != "CHANGES_REQUESTED" else "BLOCKED"


def graphql(hub: Hub, data: dict, query: str, given: dict) -> dict:
    prs = lambda branch: sorted((pr for pr in data["prs"] if pr["head"] == branch), key=lambda pr: -pr["number"])
    limit = {"cost": 1, "remaining": 4990, "limit": 5000, "resetAt": "2099-01-01T00:00:00Z"}
    if query.startswith("mutation"):
        pr = find(data, given["prId"])
        name = re.search(r"\{ (\w+)\(", query).group(1)
        data["writes"].append([name, pr["number"]])
        if name == "enablePullRequestAutoMerge":
            if given.get("expectedHeadOid", hub.head(pr)) != hub.head(pr):
                raise Refused("Head branch was modified. Review and try the merge again.")
            if readiness(pr) == "CLEAN":
                raise Refused("Pull request Pull request is in clean status")
            pr["auto"] = now()
        elif name == "disablePullRequestAutoMerge":
            pr["auto"] = None
        elif name == "dequeuePullRequest":
            pr["queued"] = None
        else:
            raise Refused(f"fake gh has no mutation {name}")
        return {"data": {name: {"pullRequest": {"number": pr["number"]}, "mergeQueueEntry": None}}}
    if "mergeQueue(branch:$branch)" in query:
        return {"data": {"repository": {"mergeQueue": data["queue"] and {"id": "MQ"} or None}}}
    if "nodes(ids:$ids)" in query:
        return {"data": {"nodes": [node(hub, find(data, one)) for one in given["ids"]]}}
    if re.search(r"r0: ?node\(id: ?\$r0\)", query):
        return texts(data, given)
    if "node(id:$" in query:
        pr = find(data, given.get("id") or given["prId"])
        merges = {"rebaseMergeAllowed": True, "squashMergeAllowed": True, "mergeCommitAllowed": True}
        return {"data": {"node": {**node(hub, pr), "repository": merges}}}
    if numbers := re.findall(r"p(\d+): pullRequest\(number", query):
        found = {f"p{one}": {"state": pr["state"], "mergeCommit": pr["commit"] and {"oid": pr["commit"]}}
                 for one in numbers for pr in data["prs"] if str(pr["number"]) == one}
        return {"data": {"repository": found}}
    repository = {f"wt_{index}": {"nodes": [node(hub, pr) for pr in prs(given[f"b{index}"])[:2]]}
                  for index in map(int, re.findall(r"wt_(\d+): pullRequests", query))}
    if "mergeQueue(branch:$mergeQueueBranch)" in query:
        entries = [{"enqueuedAt": pr["queued"], "estimatedTimeToMerge": 600, "position": place, "state": "QUEUED",
                    "pullRequest": {"headRefName": pr["head"]}}
                   for place, pr in enumerate((pr for pr in data["prs"] if pr["queued"]), 1)]
        repository["mergeQueue"] = {"entries": {"nodes": entries}} if data["queue"] else None
    if data["mode"] == "partial":
        repository.pop("wt_0", None)
    return {"data": {"repository": repository, "rateLimit": limit}}


def rest(hub: Hub, data: dict, method: str, path: str, given: dict) -> tuple[int, dict]:
    found = re.fullmatch(rf"repos/{REPO}/pulls/(\d+)(/merge|/merge-async.*)?", path)
    if not found:
        raise Refused(f"fake gh has no {method} {path}")
    pr = find(data, found.group(1))
    if method == "GET":
        return 200, {"number": pr["number"], "state": pr["state"].lower(), "body": "", "stack": None}
    data["writes"].append([found.group(2)[1:], pr["number"]])
    if given.get("sha") != hub.head(pr):
        raise Refused("Head branch was modified. Review and try the merge again. (HTTP 409)")
    if found.group(2) == "/merge":
        hub.land(pr)
        return 200, {"merged": True, "sha": pr["commit"]}
    if readiness(pr) != "CLEAN":
        return 400, {"status": "failed", "details": {"message": "Required status checks have not succeeded"}}
    pr.update(queued=now(), ejected=None)
    return 200, {"status": "enqueued", "details": {"message": "Pull request enqueued"}}


def flags(argv: list[str]) -> tuple[list[str], dict]:
    """Positional arguments, and options with every `-f key=value` merged."""
    plain, options, index = [], {"fields": {}}, 0
    while index < len(argv):
        word = argv[index]
        index += 1
        if not word.startswith("-"):
            plain.append(word)
        elif word in ("--include", "--auto", "--fill", "--draft"):
            options[word] = True
        else:
            value = argv[index]
            index += 1
            if word in ("-f", "-F"):
                key, value = value.split("=", 1)
                if key.endswith("[]"):
                    options["fields"].setdefault(key[:-2], []).append(value)
                else:
                    options["fields"][key] = value
            else:
                options[word] = value
    return plain, options


def answer(hub: Hub, argv: list[str]) -> str:
    plain, options = flags(argv)
    if plain[:2] == ["repo", "view"]:
        return json.dumps({"nameWithOwner": REPO, "url": URL})
    if plain[:2] == ["auth", "token"]:
        raise Refused("no oauth token found for github.com")
    if plain[:2] == ["pr", "create"]:
        branch = options.get("--head") or subprocess.run(["git", "branch", "--show-current"], capture_output=True,
                                                         text=True, check=True).stdout.strip()
        number = hub.open(branch, title=options.get("--title", branch))
        return f"{URL}/pull/{number}"
    with hub as data:
        reads = plain[:1] == ["api"] and not options["fields"].get("query", "").startswith("mutation") \
            and options.get("--method", "GET") == "GET" or plain[:2] in (["pr", "view"], ["pr", "list"])
        shown = {**data, **data["past"]} if reads and data["mode"] == "stale" else data
        if plain[:2] == ["pr", "view"]:
            pr = node(hub, find(shown, plain[2]))
            return json.dumps({key: pr[key] for key in options["--json"].split(",")})
        if plain[:2] == ["pr", "list"]:
            wanted = [pr for pr in shown["prs"] if pr["state"] == "OPEN" and pr["base"] == options.get("--base", pr["base"])]
            return json.dumps([{key: node(hub, pr)[key] for key in options["--json"].split(",")} for pr in wanted])
        if plain == ["api", "user"]:
            return "fixture"
        if plain == ["api", "graphql"]:
            code, body = 200, graphql(hub, shown, options["fields"].pop("query"), options["fields"])
        elif plain[:1] == ["api"]:
            code, body = rest(hub, shown, options.get("--method", "GET"), plain[1], options["fields"])
        else:
            raise Refused(f"fake gh has no command {' '.join(argv)}")
        text = json.dumps(body)
        return f"HTTP/2.0 {code} OK\r\nContent-Type: application/json\r\n\r\n{text}" if "--include" in options else text


def control(hub: Hub, argv: list[str]) -> None:
    verb, *rest_of = argv
    if verb == "create":
        Hub.create(hub.path, Path(rest_of[0]))
    elif verb == "show":
        print(json.dumps(hub.read(), indent=1))
    elif verb in ("open", "pr"):
        fields = dict(pair.split("=", 1) for pair in rest_of[1:])
        for key, value in fields.items():
            if value not in PR_KEYS.get(key, {value}):
                raise Refused(f"{key} is one of {sorted(PR_KEYS[key])}")
        print(hub.open(rest_of[0], **fields) if verb == "open" else hub.set(rest_of[0], **fields) or "ok")
    elif verb in ("merge", "close", "enqueue", "eject"):
        getattr(hub, verb)(rest_of[0])
    elif verb == "comment":
        which, login, text, *pairs = rest_of
        hub.comment(which, login, text, **dict(pair.split("=", 1) for pair in pairs))
    elif verb == "queue":
        hub.configure(queue=rest_of[0] == "on")
    elif verb == "mode":
        hub.configure(mode=rest_of[0])
    elif verb == "slow":
        hub.configure(slow=float(rest_of[0]))
    else:
        raise Refused(__doc__)


def main(argv: list[str]) -> int:
    hub = Hub(Path(os.environ["FAKE_GH_STATE"]))
    try:
        if argv[:1] == ["ctl"]:
            control(hub, argv[1:])
            return 0
        with hub as data:
            data["calls"] += 1
            mode, slow = data["mode"], data["slow"]
        time.sleep(slow)
        if mode == "down":
            print("error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com",
                  file=sys.stderr)
            return 1
        if mode == "rate-limited":
            print("gh: API rate limit exceeded for user ID 1. (HTTP 403)", file=sys.stderr)
            return 1
        print(answer(hub, argv))
        return 0
    except Refused as refusal:
        print(refusal, file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
