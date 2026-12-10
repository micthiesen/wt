#!/usr/bin/env python3
"""Rerun a Native release or Release cache run whose only failures are jobs
no runner ever picked up.

GitHub cancels a job its hosted runners do not acquire within about 15
minutes ("The job was not acquired by Runner of type hosted even after
multiple attempts"); macOS arm64 capacity does this several times a week, to
one attempt after another. Such a job never ran, so running it again is what
a person would do. A job that ran and failed, or ran into its timeout, is
left for a person. Invoked by ci-rerun.yml; DRY_RUN=1 prints the decision
without rerunning.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys

# Five attempts is over an hour of waiting on runners; past that GitHub is
# having an outage, and reruns would only queue behind it.
MAX_ATTEMPTS = 5


def never_ran(job: dict) -> bool:
    return job.get("conclusion") == "cancelled" and not job.get("runner_id")


def decide(jobs: list[dict], attempt: int, head_sha: str, branch_head: str | None) -> tuple[bool, str]:
    """Whether to rerun the attempt's failed jobs, and why."""
    unfinished = [job for job in jobs if job.get("conclusion") not in ("success", "skipped", "neutral")]
    if not unfinished:
        return False, "no job failed"
    ran = [job["name"] for job in unfinished if not never_ran(job)]
    if ran:
        return False, "jobs failed after they ran: " + ", ".join(ran)
    if attempt >= MAX_ATTEMPTS:
        return False, f"attempt {attempt} is the last automatic one"
    # A rerun joins the branch's concurrency group, where it would cancel
    # the newer commit's run.
    if branch_head is not None and branch_head != head_sha:
        return False, f"the branch has moved on to {branch_head[:12]}"
    names = ", ".join(job["name"] for job in unfinished)
    return True, f"no runner picked up: {names}"


def gh(*args: str) -> str:
    return subprocess.run(["gh", *args], check=True, capture_output=True, text=True).stdout


def main(env=os.environ) -> int:
    repository = env["REPOSITORY"]
    run_id = env["RUN_ID"]
    attempt = int(env["RUN_ATTEMPT"])
    pages = gh("api", "--paginate", "--slurp", f"repos/{repository}/actions/runs/{run_id}/attempts/{attempt}/jobs")
    jobs = [job for page in json.loads(pages) for job in page["jobs"]]
    branch_head = None
    if env["HEAD_BRANCH"] == "main":
        branch_head = gh("api", f"repos/{repository}/commits/main", "--jq", ".sha").strip()
    rerun, reason = decide(jobs, attempt, env["HEAD_SHA"], branch_head)
    print(("rerun: " if rerun else "no rerun: ") + reason)
    if rerun and env.get("DRY_RUN") != "1":
        gh("api", "--method", "POST", f"repos/{repository}/actions/runs/{run_id}/rerun-failed-jobs")
    return 0


if __name__ == "__main__":
    sys.exit(main())
