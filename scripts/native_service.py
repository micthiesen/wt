"""The board's two modes for the native checks, and proof that a check left
no wt service behind.

A board starts the repository's wt service and connects to it unless
WT_SERVICE=off (or [service] enabled = false) runs the engine in the
board's own process. A started service outlives its board (keep_running),
so every check that starts a board in service mode stops it with
`wt service stop` and asserts nothing is left. Nothing may wait for the
service's own self-check, which only notices a removed fixture after 30 s.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import time

MODES = ("service", "in-process")


def add_mode_argument(parser) -> None:
    parser.add_argument(
        "--mode", choices=MODES, default="service",
        help="service (default, as users run it): the board starts the wt service and is its client; "
             "in-process: WT_SERVICE=off, the board runs the engine itself")


def board_env(env: dict[str, str], mode: str) -> dict[str, str]:
    return dict(env, WT_SERVICE="on" if mode == "service" else "off")


def state_files(home: Path) -> list[Path]:
    return sorted((Path(home) / ".local/state/wt/service").glob("*/state.json"))


def recorded_pids(home: Path) -> set[int]:
    """Services recorded under this fixture's home (not in-process boards)."""
    pids = set()
    for path in state_files(home):
        try:
            state = json.loads(path.read_text())
        except (OSError, ValueError):
            continue  # replaced or removed while we read it
        if not state.get("in_process_board"):
            pids.add(int(state["pid"]))
    return pids


def alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def assert_none_left(home: Path, pids=(), timeout: float = 10) -> None:
    """No service state under `home` and none of `pids` still running."""
    deadline = time.monotonic() + timeout
    while True:
        left = sorted(pid for pid in pids if alive(pid))
        files = state_files(home)
        if not left and not files:
            return
        if time.monotonic() >= deadline:
            raise AssertionError(f"a wt service was left behind: running pids {left}, state files {files}")
        time.sleep(0.05)


def stop_services(binary, env: dict[str, str], cwd: Path, home: Path, timeout: float = 30) -> str:
    """Stop this fixture's service as a person would and prove it is gone."""
    pids = recorded_pids(home)
    done = subprocess.run([str(binary), "service", "stop"], cwd=cwd, env=env,
                          capture_output=True, text=True, timeout=timeout + 70)
    assert done.returncode == 0, f"wt service stop failed ({done.returncode}): {done.stdout}{done.stderr}"
    assert_none_left(home, pids, timeout)
    return done.stdout


def finish(mode: str, binary, env: dict[str, str], cwd: Path, home: Path) -> None:
    """End of a check: stop the service a service-mode board started, and in
    either mode assert no service is left (an in-process board starts none)."""
    if mode == "service":
        stop_services(binary, env, cwd, home)
    else:
        assert_none_left(home, timeout=0)
