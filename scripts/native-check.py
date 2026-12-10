#!/usr/bin/env python3
"""Run the complete native end-to-end suite shared by local validation and CI."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]

# A wt session pins its own configuration in the environment (WT_CONFIG,
# WT_REPO_CONFIG, WT_AGENT, the install root). Checks that inherited it ran the
# candidate with the developer's settings: `wt open` hid their terminal.
KEPT_WT_VARIABLES = frozenset({"WT_BUILD_ID", "WT_LOG"})


def check_environment(ambient) -> dict[str, str]:
    """The caller's environment without its wt session."""
    return {name: value for name, value in ambient.items()
            if not name.startswith("WT_") or name in KEPT_WT_VARIABLES}


@dataclass(frozen=True)
class Check:
    name: str
    args: tuple[str, ...]
    env: dict[str, str] = field(default_factory=dict)
    # Measures machine resources or terminal responsiveness, so it runs after
    # the shared checks, alone: parallel load would make its deadlines flaky.
    exclusive: bool = False


def plan(binary: Path, output: Path, system: str) -> list[Check]:
    if system not in {"Darwin", "Linux"}:
        raise ValueError(f"native checks support Linux and macOS, got {system}")
    binary = str(binary)

    def check(name: str, script: str, *args: str, env=None, exclusive=False) -> Check:
        return Check(name, (sys.executable, f"scripts/native-{script}-check.py", *args), env or {},
                     exclusive)

    def both(name: str, script: str, *args: str, output_leaf: str, exclusive=False) -> list[Check]:
        """A check whose subject differs between the board's modes: as users
        run it (the board starts the wt service), then in-process."""
        return [
            check(name, script, *args, "--output", str(output / output_leaf), exclusive=exclusive),
            check(f"{name} (in-process)", script, *args, "--mode", "in-process",
                  "--output", str(output / f"{output_leaf}-in-process"), exclusive=exclusive),
        ]

    checks = [
        check("bootstrap installation and launcher recovery", "install"),
        check("release installation, update and rollback", "release", "--binary", binary,
              "--launcher", str(Path(binary).with_name("wt-launcher"))),
        *both("terminal liveness and filesystem refresh", "ui", "--binary", binary,
              "--sections", "--feeds", "--links", output_leaf="wt-native-ui", exclusive=True),
        *both("shutdown with Git children in flight", "ui", "--binary", binary,
              "--exit-signal", "TERM", output_leaf="wt-native-signal", exclusive=True),
        *both("terminal handoff and return", "session", "--binary", binary,
              output_leaf="wt-native-session", exclusive=True),
        check("detached lifecycle and CLI prompts", "lifecycle",
              env={"WT_NATIVE_BIN": binary, "WT_GITHUB": "off"}),
        check("cleanup safety", "cleanup", env={"WT_NATIVE_BIN": binary}),
        check("owned resource cleanup", "resource-cleanup", binary),
        check("dev-server lifecycle", "dev", "--binary", binary),
        check("durable action workers", "actions", "--binary", binary,
              "--output", str(output / "wt-native-actions")),
        check("controller service RPC and accepted shutdown drain", "controller", "--binary", binary),
        check("wt service lifecycle: start, share, restart, crash, stop, update", "service", "--binary", binary,
              "--launcher", str(Path(binary).with_name("wt-launcher")), "--output", str(output / "wt-native-service")),
        check("worker protocol and SSH forwarding", "remote", "--binary", binary),
        check("host reconnect and runtime updates", "host", "--binary", binary),
        # The worker protocol checks are the same in either mode; only the
        # board's own remote connection phase differs.
        check("remote host connection and reconnect (in-process)", "host", "--binary", binary,
              "--mode", "in-process", "--board-only"),
        check("CLI commands and diagnostics", "command", binary),
        *both("optimistic creation and navigation", "ui", "--binary", binary,
              "--create", "--create-section", output_leaf="wt-native-create", exclusive=True),
        *both("overlapping removal and prompt responsiveness", "ui", "--binary", binary,
              "--removal", output_leaf="wt-native-removal", exclusive=True),
    ]
    if system == "Linux":
        checks.append(check("Linux CPU and RAM workload limits", "workload", "--binary", binary,
                            "--output", str(output / "wt-native-workload"), exclusive=True))
    if system == "Darwin":
        checks.append(check("webhooks and service ownership", "events", "--binary", binary))
    return checks


def services_of(token: str) -> dict[int, str]:
    """`wt service run` processes that carry this check's token, which a
    service inherits from the board that started it."""
    listed = subprocess.run(["ps", "-Aww", "-o", "pid=,command="], capture_output=True, text=True).stdout
    found = {}
    for line in listed.splitlines():
        pid, _, command = line.strip().partition(" ")
        if " service run" not in command:
            continue
        environment = subprocess.run(["ps", "eww", "-o", "command=", "-p", pid],
                                     capture_output=True, text=True).stdout
        if f"WT_NATIVE_CHECK={token}" in environment.split():
            found[int(pid)] = command
    return found


def run_check(check: Check, environment: dict[str, str], run, leaks=services_of, **kwargs):
    """Run one check with its own tmux socket directory, removed afterwards.
    tmux never deletes a socket file, so checks would otherwise leave one in
    the user's /tmp/tmux-<uid> per server; a check may still set its own.

    A check must stop every wt service its boards started. Each check's
    environment carries its own token, so a service it left running is
    found by that token even while other checks run beside it."""
    tmux_tmp = tempfile.mkdtemp(prefix="wt-tmux-", dir="/tmp")
    token = uuid.uuid4().hex
    started = time.monotonic()
    try:
        env = {**environment, "TMUX_TMPDIR": tmux_tmp, "WT_NATIVE_CHECK": token, **check.env}
        result = run(check.args, cwd=ROOT, env=env, check=False, **kwargs)
    finally:
        shutil.rmtree(tmux_tmp, ignore_errors=True)
    left = leaks(token)
    if left:
        message = f"{check.name} left wt services running: " + ", ".join(
            f"pid {pid} ({command})" for pid, command in sorted(left.items()))
        print(message, file=sys.stderr, flush=True)
        if result.returncode == 0:
            result = subprocess.CompletedProcess(result.args, 1, getattr(result, "stdout", None))
    try:
        result.elapsed = time.monotonic() - started
    except AttributeError:
        pass
    return result


def run_parallel(checks: list[Check], environment: dict[str, str], jobs: int,
                 run=subprocess.run) -> int:
    """Run shared checks `jobs` at a time, then exclusive ones alone. Each
    check's output is captured and printed whole when it finishes."""
    shared = [check for check in checks if not check.exclusive]
    exclusive = [check for check in checks if check.exclusive]
    if jobs <= 1 or len(shared) <= 1:
        return run_checks(checks, environment, run)

    def one(check: Check):
        try:
            return check, run_check(check, environment, run,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        except OSError as error:
            return check, error

    failed = 0
    with ThreadPoolExecutor(max_workers=jobs) as pool:
        for done, (check, result) in enumerate(pool.map(one, shared), 1):
            print(f"\n[{done}/{len(checks)}] {check.name}", flush=True)
            print(shlex.join(check.args), flush=True)
            if isinstance(result, OSError):
                print(f"FAILED to start {check.name}: {result}", file=sys.stderr, flush=True)
                failed = failed or 127
                continue
            sys.stdout.write((result.stdout or b"").decode(errors="replace"))
            print(f"({check.name}: {getattr(result, 'elapsed', 0):.1f} s)", flush=True)
            if result.returncode:
                print(f"FAILED: {check.name} (exit {result.returncode})", file=sys.stderr, flush=True)
                failed = failed or (result.returncode if result.returncode > 0 else 128 - result.returncode)
    if failed:
        return failed
    code = run_checks(exclusive, environment, run, quiet_success=True) if exclusive else 0
    if code == 0:
        print(f"\nAll {len(checks)} native checks passed.", flush=True)
    return code


def run_checks(checks: list[Check], environment: dict[str, str], run=subprocess.run,
               quiet_success: bool = False) -> int:
    for index, check in enumerate(checks, 1):
        print(f"\n[{index}/{len(checks)}] {check.name}", flush=True)
        print(shlex.join(check.args), flush=True)
        try:
            result = run_check(check, environment, run)
        except OSError as error:
            print(f"FAILED to start {check.name}: {error}", file=sys.stderr, flush=True)
            return 127
        print(f"({check.name}: {getattr(result, 'elapsed', 0):.1f} s)", flush=True)
        if result.returncode:
            print(f"FAILED: {check.name} (exit {result.returncode})", file=sys.stderr, flush=True)
            return result.returncode if result.returncode > 0 else 128 - result.returncode
    if not quiet_success:
        print(f"\nAll {len(checks)} native checks passed.", flush=True)
    return 0


def verify_identity(binary: Path, expected: str, run=subprocess.run) -> bool:
    command = (str(binary), "--_boot-probe")
    print(f"Checking candidate identity: {shlex.join(command)}", flush=True)
    try:
        probe = run(command, cwd=ROOT, text=True, capture_output=True, timeout=10, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        print(f"Candidate boot probe failed: {error}", file=sys.stderr, flush=True)
        return False
    # This small machine-readable probe is captured for validation, then shown
    # in full. The native checks themselves inherit the live terminal streams.
    print(probe.stdout, end="", flush=True)
    print(probe.stderr, end="", file=sys.stderr, flush=True)
    fields = probe.stdout.strip().split(":")
    if (probe.returncode != 0 or len(fields) != 3 or fields[0] != "wt-build-id"
            or fields[1] != expected or not fields[2]):
        print(f"Candidate build identity does not match WT_BUILD_ID={expected}; "
              "rebuild with that WT_BUILD_ID before running native checks.", file=sys.stderr, flush=True)
        return False
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/wt"))
    parser.add_argument("--output", type=Path, help="retained UI/session/action diagnostics directory")
    parser.add_argument("--build", action="store_true", help="build workspace bins/examples first; otherwise use the existing build")
    parser.add_argument("--jobs", type=int, default=int(os.environ.get("WT_NATIVE_JOBS", "1")),
                        help="checks to run at once (default 1, or WT_NATIVE_JOBS)")
    args = parser.parse_args()
    environment = check_environment(os.environ)
    if not re.fullmatch(r"[0-9a-fA-F]{40}|[0-9a-fA-F]{64}", environment.get("WT_BUILD_ID", "")):
        parser.error("WT_BUILD_ID must be the full Git SHA used to build the candidate")
    if args.build:
        code = run_checks([Check("build native prerequisites", ("cargo", "build", "--workspace", "--bins", "--examples", "--locked"))], environment)
        if code:
            return code
    binary = args.binary.resolve()
    for required in (binary, binary.with_name("wt-launcher")):
        if not required.is_file() or not os.access(required, os.X_OK):
            parser.error(f"missing executable {required}; run cargo build --workspace --bins --examples --locked with WT_BUILD_ID set, or use --build")
    if not verify_identity(binary, environment["WT_BUILD_ID"]):
        return 1
    output = args.output.resolve() if args.output else Path(tempfile.mkdtemp(prefix="wt-native-check-"))
    output.mkdir(parents=True, exist_ok=True)
    print(f"Native check diagnostics: {output}", flush=True)
    try:
        checks = plan(binary, output, platform.system())
    except ValueError as error:
        parser.error(str(error))
    return run_parallel(checks, environment, args.jobs)


if __name__ == "__main__":
    raise SystemExit(main())
