"""What the native checks expect wt to say, written once.

The checks read wt's own words: worktree names, CLI lines, toasts,
confirmation titles and clock times. Each kind is built here, so a change of
wording is one edit in this file. A worktree's ID comes from the fixture's
own `wt ls --json`: wt issues IDs, and a check that wrote them down broke
each time the issuing scheme changed. Fixture data (commit subjects, titles
a check types) stays in the check that made it.
"""

from __future__ import annotations

import json
import re
import subprocess

# wt_core::WORKTREE_ID_ALPHABET; test-native-check.py holds the two together.
ID_ALPHABET = "ABCDEFGHJKMNPQRSTUVWXYZ23456789"
ID = f"[{ID_ALPHABET}]{{2}}"
# A clock time as wt writes it: 02:29PM.
CLOCK = r"\d\d:\d\d[AP]M"


def worktree_ids(binary, env, cwd) -> dict[str, str | None]:
    """Each live worktree's ID by slug, as `wt ls --json` reports it. A
    worktree made outside wt has none until an engine (the service or an
    in-process board) has started, so read this after the board is up."""
    listed = subprocess.run([str(binary), "ls", "--json"], env=env, cwd=cwd, check=True,
                            capture_output=True, text=True, timeout=60)
    return {row["slug"]: row.get("id") for row in json.loads(listed.stdout) if row.get("kind") == "live"}


def worktree_names(binary, env, cwd) -> dict[str, str]:
    """Each live worktree's `name` by slug."""
    return {slug: name(worktree_id, slug)
            for slug, worktree_id in worktree_ids(binary, env, cwd).items()}


def name(worktree_id: str | None, slug: str) -> str:
    """How text names a worktree: `B4 slug`, or the bare slug before it has an ID."""
    return f"{worktree_id} {slug}" if worktree_id else slug


def compact(data: bytes) -> bytes:
    """Terminal output without escapes or whitespace. Ratatui patches only the
    cells that change and may skip blank cells with cursor moves, so the
    board's words are compared without their spacing."""
    return re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]|\s+", b"", data)


def squeezed(text: str) -> bytes:
    """`text` as `compact` leaves it in terminal output."""
    return compact(text.encode())


# The board.
# Followed by where: `B4 slug · shell`, or a slot such as `manager`.
RETURNED = "Returned from "
NEW_NAME_PROMPT = "New worktree name:"
STILL_CREATING = "worktree is still being created"
REMOVAL_REVIEW = "Review removal hazards"
CLEAR_CACHES_CONFIRM = "Clear derived caches?"
CACHES_CLEARED = "Cleared caches"
# The history pane's heading over removed worktrees: `removed · 3`.
HISTORY_REMOVED = "removed · "
OTHER_SESSIONS = "other sessions"
STALE_REFUSAL = "Changed since you looked"
NOTHING_TO_CLOSE = "isn't live, nothing to close"


def primary_harness(harness: str) -> str:
    return f"Primary harness: {harness}"


def sessions_palette(worktree: str, harness: str) -> str:
    """The session palette's title for a worktree's `harness` slot."""
    return f"Sessions · {worktree} · {harness} ·"


def closed_session(harness: str) -> str:
    return f"Closed {harness} session"


def remove_confirm(worktree: str) -> str:
    return f"Remove {worktree}?"


def move_to_section(worktree: str) -> str:
    return f"Move {worktree} to section"


def renamed(title: str) -> re.Pattern[bytes]:
    """The toast after `t` renames a worktree to `title` (`Renamed B4 slug to
    title`), matched against `compact` output."""
    return re.compile(rb"Renamed(?:" + ID.encode() + rb")?\S*?to" + re.escape(squeezed(title)))


def created(slug: str) -> re.Pattern[str]:
    """The toast naming a new worktree; group 1 is the ID it was issued."""
    return re.compile(rf"Created ({ID}) {re.escape(slug)}")


def board_summary(count: int, removing: int) -> str:
    return f"{count} worktrees · {removing} removing"


# The CLI.
def removed(worktree: str) -> str:
    """`wt rm` and `wt clean` reporting a removal."""
    return f"removed {worktree}"


def wakes(worktree: str) -> str:
    """`wt wake` confirming whom it will wake."""
    return f"wakes {worktree}"


def missed_wake(worktree: str) -> str:
    """One wake-up in the missed wake-ups notice."""
    return f"wake-up for {worktree}, due "


LATE_WAKE_PROMPT = re.compile(
    rf"\[wt\] It is {CLOCK}: the wake-up (you set|\S+ set for you), due .+, arrives .+ late\.\n"
    r"Check that the step still makes sense now before you act on it\.\n")
