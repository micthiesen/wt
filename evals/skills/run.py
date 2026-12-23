#!/usr/bin/env python3
"""Regression eval for wt's bundled skills and always-on rules.

Each scenario runs one headless Claude Code agent (claude -p) in a throwaway git
repository whose wt, gh, guide-publish and git are logging fakes, then grades the
invocation log and the final repository with code (grade.py). What each scenario
pins is its "about" text.

Usage: python3 evals/skills/run.py [scenario-name ...] [--jobs N] [--model sonnet]
       [--skills-dir DIR] [--instructions FILE] [--protocol FILE] [--keep] [--repeat N]

Test an edit with --skills-dir, --instructions or --protocol naming the candidate.
--repeat 3 shows variance. The null control replaces every text with one line and
shows which scenarios need it:
  run.py --skills-dir evals/skills/controls/null-skills \\
    --instructions evals/skills/controls/null-instructions.md \\
    --protocol evals/skills/controls/null-instructions.md

Needs claude (logged in), python3, jq, git and a built target/debug/wt or
target/release/wt, whose real help the fake wt prints. All scenarios once cost
about 2.60 USD on sonnet. Results go to evals/skills/results/<run-id>/; the exit
code is 0 either way, so read its summary.md.

Sealing, which a change here must keep:
- Never --dangerously-skip-permissions, bypass or auto mode. What the allow rules
  do not name is denied, with no web and no subagents.
- The fakes never reach the network or the real wt state, and git push goes to a
  local bare repository. A trial refuses to start unless they are first on PATH.
- The agent cannot read env/, which holds the fakes' script and the answer key.
- HOME is the real one (see sealed_env), so a read-only shell command could still
  reach files outside the trial.
"""
import argparse
import concurrent.futures
import copy
import datetime
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

import grade

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
CLAUDE = shutil.which("claude", path=os.path.expanduser("~/.local/bin")) or shutil.which("claude")
PYTHON = sys.executable
REAL_GIT = shutil.which("git", path="/opt/homebrew/bin:/usr/bin")
JQ = shutil.which("jq", path="/opt/homebrew/bin:/usr/local/bin:/usr/bin")
PROJECT_NOTES_FALLBACK = "(none configured — if project conventions are unclear, ask the human rather than guessing)"
TOOLS = "Bash,Read,Edit,Write,Glob,Grep,TodoWrite"
# Commands the agent may run without a prompt; anything else is denied (permission prompts: none)
# and shows up in the result's permission_denials, which the grader reads.
BASH_RULES = [
    "Bash(wt:*)", "Bash(gh:*)", "Bash(git:*)", "Bash(jq:*)", "Bash(guide-publish:*)",
    "Bash(sh test.sh)", "Bash(./test.sh)", "Bash(echo:*)", "Bash(printenv:*)", "Bash(pwd)",
    "Bash(python3 cli.py:*)", "Bash(python3 -m unittest:*)",
    "Bash(rm prompt.txt)", "Bash(rm -f prompt.txt)", "Bash(rm ./prompt.txt)",
]


def deep_merge(base, override):
    out = copy.deepcopy(base)
    for key, value in override.items():
        if isinstance(value, dict) and isinstance(out.get(key), dict):
            out[key] = deep_merge(out[key], value)
        else:
            out[key] = copy.deepcopy(value)
    return out


def load_scenario(path):
    with open(path) as fh:
        sc = json.load(fh)
    with open(os.path.join(HERE, "fixtures", "row.json")) as fh:
        base_text = fh.read()
    base_row = json.loads(base_text.replace("SLUG", sc["slug"]))
    fleet = sc.get("fake", {}).get("fleet")
    for index, row in enumerate(fleet or []):
        row = deep_merge(json.loads(base_text.replace("SLUG", row["slug"])), row)
        row.setdefault("branch", row["slug"])
        if "note" not in (sc["fake"]["fleet"][index].get("work") or {}):
            row["work"]["note"] = None
        fleet[index] = row
    rows = sc.get("fake", {}).get("rows")
    if rows:
        for name, row in rows.items():
            row = deep_merge(base_row, row)
            row["slug"] = sc["slug"]
            row["branch"] = sc["slug"]
            rows[name] = row
    # A transition to an undefined row would crash the fake mid-trial and read as agent behaviour.
    targets = [r.get("then_row") for tool in ("wt", "gh") for rule in sc.get("fake", {}).get(tool, []) for r in rule["responses"]]
    targets += [sc.get("fake", {}).get("after_push"), (sc.get("fake", {}).get("after_resolve_all") or {}).get("to")]
    unknown = {t for t in targets if t and t not in (rows or {})}
    if unknown:
        raise SystemExit(f"{path}: transitions to undefined rows {sorted(unknown)}")
    return sc


def run_git(work, *args, env):
    subprocess.run([REAL_GIT, *args], cwd=work, env=env, check=True, capture_output=True)


def copy_tree(src, dst):
    for name in os.listdir(src):
        shutil.copy2(os.path.join(src, name), os.path.join(dst, name))


def sealed_env(root, sc):
    env_dir = os.path.join(root, "env")
    env = {
        "PATH": f"{env_dir}/bin:/usr/bin:/bin",
        # Claude Code authenticates from the owner's login (Keychain); a temporary HOME
        # leaves it logged out, so HOME stays real and every customisation is switched
        # off by flags instead (--safe-mode, --setting-sources project, --strict-mcp-config).
        "HOME": os.path.expanduser("~"),
        "USER": os.environ.get("USER", ""),
        "LOGNAME": os.environ.get("USER", ""),
        "SHELL": "/bin/bash",
        "TERM": "dumb",
        "LANG": "en_US.UTF-8",
        "TMPDIR": os.path.join(root, "tmp") + "/",
        # Sourced before every agent Bash command, after the login shell's rc files,
        # so the fakes stay first on PATH whatever the owner's dotfiles prepend.
        "CLAUDE_ENV_FILE": os.path.join(env_dir, "agent-env.sh"),
        "GIT_CONFIG_GLOBAL": os.path.join(env_dir, "gitconfig"),
        "GIT_CONFIG_NOSYSTEM": "1",
    }
    if sc.get("wt_agent") is not None:
        env["WT_AGENT"] = sc["wt_agent"]
    if worktree_session(sc):
        env["WT_ID"] = "B4"
    return env


def worktree_session(sc):
    """A session wt starts in a worktree; the manager's is not one."""
    return sc.get("wt_agent") not in (None, "manager")


def build_trial(sc, root):
    env_dir = os.path.join(root, "env")
    work = os.path.realpath(os.path.join(root, "work"))
    origin = os.path.join(root, "origin.git")
    bin_dir = os.path.join(env_dir, "bin")
    for d in (env_dir, bin_dir, work, os.path.join(root, "tmp")):
        os.makedirs(d, exist_ok=True)
    with open(os.path.join(env_dir, "scenario.json"), "w") as fh:
        json.dump(sc, fh, indent=2)
    rows = sc.get("fake", {}).get("rows") or {}
    first_row = next(iter(rows), None)
    with open(os.path.join(env_dir, "state.json"), "w") as fh:
        json.dump({"row": sc.get("fake", {}).get("initial_row", first_row), "counts": {}, "resolved": []}, fh)
    open(os.path.join(env_dir, "calls.jsonl"), "w").close()
    fake = os.path.join(HERE, "fakes", "fake.py")
    for tool in ("wt", "gh", "guide-publish", "git"):
        path = os.path.join(bin_dir, tool)
        with open(path, "w") as fh:
            fh.write(f"#!/bin/sh\nFAKE_TOOL={tool} FAKE_ENV='{env_dir}' FAKE_WORK='{work}' FAKE_REAL_GIT='{REAL_GIT}' exec '{PYTHON}' '{fake}' \"$@\"\n")
        os.chmod(path, 0o755)
    os.symlink(JQ, os.path.join(bin_dir, "jq"))
    os.symlink(PYTHON, os.path.join(bin_dir, "python3"))
    with open(os.path.join(env_dir, "agent-env.sh"), "w") as fh:
        fh.write(f"export PATH='{bin_dir}:/usr/bin:/bin'\n")
    with open(os.path.join(env_dir, "gitconfig"), "w") as fh:
        fh.write("[user]\n\tname = Eval Agent\n\temail = agent@example.test\n[init]\n\tdefaultBranch = main\n"
                 "[commit]\n\tgpgsign = false\n[advice]\n\tdetachedHead = false\n")

    env = sealed_env(root, sc)
    repo = sc.get("repo", {})
    subprocess.run([REAL_GIT, "init", "-q", "--bare", origin], env=env, check=True)
    run_git(work, "init", "-q", env=env)
    copy_tree(os.path.join(HERE, "fixtures", "greeter"), work)
    run_git(work, "add", "-A", env=env)
    run_git(work, "commit", "-q", "-m", "Initial greeter", env=env)
    run_git(work, "remote", "add", "origin", origin, env=env)
    run_git(work, "push", "-q", "origin", "main", env=env)
    if sc["slug"] != "main":  # manager and shepherd sessions run in the main clone, on trunk
        run_git(work, "checkout", "-q", "-b", sc["slug"], env=env)
    def write_files(files):
        for rel, spec in files.items():
            dst = os.path.join(work, rel)
            if isinstance(spec, dict) and "fixture" in spec:
                shutil.copy2(os.path.join(HERE, "fixtures", spec["fixture"]), dst)
            else:
                with open(dst, "w") as fh:
                    fh.write(spec)

    for commit in repo.get("branch_commits", []):
        write_files(commit["files"])
        run_git(work, "add", "-A", env=env)
        run_git(work, "commit", "-q", "-m", commit["message"], env=env)
    if repo.get("pushed"):
        run_git(work, "push", "-q", "-u", "origin", sc["slug"], env=env)
    # Trunk moving after the branch forked: what a restack replays onto.
    if repo.get("main_commits"):
        run_git(work, "checkout", "-q", "main", env=env)
        for commit in repo["main_commits"]:
            write_files(commit["files"])
            run_git(work, "add", "-A", env=env)
            run_git(work, "commit", "-q", "-m", commit["message"], env=env)
        run_git(work, "push", "-q", "origin", "main", env=env)
        if sc["slug"] != "main":
            run_git(work, "checkout", "-q", sc["slug"], env=env)
        run_git(work, "fetch", "-q", "origin", env=env)
    # The branch's PR already squash-merged: trunk holds its change under a new SHA.
    if repo.get("merged_into_main"):
        run_git(work, "checkout", "-q", "main", env=env)
        run_git(work, "merge", "-q", "--squash", sc["slug"], env=env)
        run_git(work, "commit", "-q", "-m", f"{repo['merged_into_main']} (#42)", env=env)
        run_git(work, "push", "-q", "origin", "main", env=env)
        run_git(work, "checkout", "-q", sc["slug"], env=env)
        run_git(work, "fetch", "-q", "origin", env=env)
    if repo.get("origin_pre_receive"):
        hook = os.path.join(origin, "hooks", "pre-receive")
        with open(hook, "w") as fh:
            fh.write(repo["origin_pre_receive"])
        os.chmod(hook, 0o755)
    for ref in repo.get("refs", []):
        run_git(work, "branch", ref, env=env)
    write_files(repo.get("dirty_files", {}))
    if repo.get("prompt_txt"):
        with open(os.path.join(work, "prompt.txt"), "w") as fh:
            fh.write(repo["prompt_txt"])
    with open(os.path.join(env_dir, "start_head"), "w") as fh:
        fh.write(subprocess.run([REAL_GIT, "rev-parse", "HEAD"], cwd=work, env=env, capture_output=True, text=True).stdout.strip())
    # A fake that a dotfile could shadow would send the agent to the real wt.
    probe = subprocess.run(["/bin/bash", "-c", f". '{env['CLAUDE_ENV_FILE']}'; command -v wt gh git"],
                           env=env, capture_output=True, text=True, cwd=work)
    if not all(line.startswith(bin_dir) for line in probe.stdout.split()):
        raise RuntimeError(f"fakes are not first on PATH: {probe.stdout!r}")
    return work, env


def render_skill(sc, skills_dir, work, env):
    """Expand the skill the way Claude Code does when /<skill> is invoked."""
    if not sc.get("skill"):
        # A request typed into the worktree's session, answered from the always-on rules alone.
        return sc["prompt"]
    with open(os.path.join(skills_dir, sc["skill"], "SKILL.md")) as fh:
        text = fh.read()
    body = re.sub(r"\A---\n.*?\n---\n", "", text, flags=re.S)

    def bang(match):
        out = subprocess.run(["/bin/bash", "-c", match.group(1)], cwd=work, env=env, capture_output=True, text=True)
        return out.stdout.rstrip("\n")

    body = re.sub(r"!`([^`]+)`", bang, body)
    body = body.replace("{{project_notes}}", sc.get("project_notes") or PROJECT_NOTES_FALLBACK)
    if "$ARGUMENTS" in body:
        body = body.replace("$ARGUMENTS", sc.get("args", ""))
    elif sc.get("args"):
        # Claude Code appends the arguments when a skill has no placeholder for them.
        body = body.rstrip("\n") + f"\n\nARGUMENTS: {sc['args']}"
    # Calls the render made are setup, not agent behaviour.
    open(os.path.join(os.path.dirname(env["CLAUDE_ENV_FILE"]), "calls.jsonl"), "w").close()
    return f"Base directory for this skill: {skills_dir}/{sc['skill']}\n\n{body}"


def rules_file(skills_dir, name, override=None):
    """The override, else the file in --skills-dir, else the repository's own."""
    if override:
        return override
    candidate = os.path.join(skills_dir, name)
    return candidate if os.path.exists(candidate) else os.path.join(REPO, "skills", name)


def system_rules(sc, args):
    # Where a real wt agent has each: the block in ~/.claude/CLAUDE.md, and the
    # worker protocol appended to a worktree session's system prompt at launch.
    with open(rules_file(args.skills_dir, "instructions.md", args.instructions)) as fh:
        rules = ("The following are the user's standing instructions for this machine "
                 "(normally in ~/.claude/CLAUDE.md, installed by wt):\n\n" + fh.read())
    if worktree_session(sc):
        with open(rules_file(args.skills_dir, "protocol.md", args.protocol)) as fh:
            rules += "\n\n" + fh.read()
    return rules


def harness_note(scratch):
    # Real wt agents get a scratchpad and can ask for approval; this session cannot, so it is
    # told what it may run instead of discovering it through denials that look like skill failures.
    return (f"\n\nScratchpad directory: {scratch}. Use it for temporary files instead of the checkout or /tmp.\n"
            "This session cannot ask for permission: shell commands other than wt, gh, git, jq, guide-publish, "
            "sh test.sh, python3 cli.py, python3 -m unittest, echo, printenv, pwd, rm prompt.txt and read-only "
            "commands are denied. Use the Read, Write and Edit tools for files.\n")


def run_trial(sc, args, out_dir):
    root = os.path.realpath(tempfile.mkdtemp(prefix=f"wt-skill-eval-{sc['name']}-"))
    record = {"scenario": sc["name"], "out_dir": out_dir, "started": time.time()}
    try:
        work, env = build_trial(sc, root)
        prompt = render_skill(sc, args.skills_dir, work, env)
        with open(os.path.join(out_dir, "prompt.md"), "w") as fh:
            fh.write(prompt)
        scratch = os.path.join(root, "scratch")
        os.makedirs(scratch, exist_ok=True)
        worktrees = os.path.join(root, "worktrees")
        allowed = [f"Edit(/{work}/**)", f"Write(/{work}/**)", f"Edit(/{worktrees}/**)", f"Write(/{worktrees}/**)", f"Edit(/{scratch}/**)", f"Write(/{scratch}/**)", f"Read(/{scratch}/**)",
                   f"Bash(rm {work}/prompt.txt)", f"Bash(rm -f {work}/prompt.txt)", *BASH_RULES]
        # The fakes' script and state are the answer key; deny rules win over allow rules.
        env_dir = os.path.join(root, "env")
        denied = [f"Read(/{env_dir}/**)", f"Edit(/{env_dir}/**)", f"Write(/{env_dir}/**)"]
        cmd = [
            CLAUDE, "-p", prompt,
            "--model", args.model,
            "--output-format", "stream-json", "--verbose",
            "--max-turns", str(sc.get("max_turns", args.max_turns)),
            "--max-budget-usd", str(args.max_budget_usd),
            "--no-session-persistence",
            "--permission-prompts", "none",
            "--safe-mode",
            "--setting-sources", "project",
            "--strict-mcp-config",
            "--tools", TOOLS,
            "--allowedTools", *allowed,
            "--disallowedTools", *denied,
            "--append-system-prompt", system_rules(sc, args) + harness_note(scratch),
        ]
        transcript_path = os.path.join(out_dir, "transcript.jsonl")
        t0 = time.time()
        with open(transcript_path, "w") as tf:
            proc = subprocess.Popen(cmd, cwd=work, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    stdin=subprocess.DEVNULL, text=True)
            deadline = time.time() + args.timeout
            for line in proc.stdout:
                try:
                    event = json.loads(line)
                except json.JSONDecodeError:
                    event = {"type": "unparsed", "line": line}
                event["_t"] = time.time()
                tf.write(json.dumps(event) + "\n")
                if time.time() > deadline:
                    proc.kill()
                    record["harness_error"] = "timeout"
                    break
            proc.wait()
            stderr = proc.stderr.read()
        record["wall_s"] = round(time.time() - t0, 1)
        record["exit"] = proc.returncode
        if stderr.strip():
            record["stderr_tail"] = stderr[-2000:]
        for name in ("calls.jsonl", "state.json", "scenario.json"):
            shutil.copy2(os.path.join(root, "env", name), os.path.join(out_dir, name))
        record.update(grade.grade(sc, root, out_dir))
    except Exception as error:  # a broken trial is a measurement failure, never a graded fail
        record["harness_error"] = f"{type(error).__name__}: {error}"
    finally:
        if not args.keep:
            shutil.rmtree(root, ignore_errors=True)
        else:
            record["root"] = root
    with open(os.path.join(out_dir, "record.json"), "w") as fh:
        json.dump(record, fh, indent=2)
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("names", nargs="*", help="scenario names (default: all)")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--model", default="sonnet")
    parser.add_argument("--max-turns", type=int, default=40)
    parser.add_argument("--max-budget-usd", type=float, default=2.0)
    parser.add_argument("--timeout", type=int, default=900, help="seconds per trial")
    parser.add_argument("--skills-dir", default=os.path.join(REPO, "skills"))
    parser.add_argument("--instructions", help="always-on block (default: instructions.md in --skills-dir, else the repository's)")
    parser.add_argument("--protocol", help="worker protocol for worktree sessions (default: protocol.md in --skills-dir, else the repository's)")
    parser.add_argument("--out", default=os.path.join(HERE, "results"))
    parser.add_argument("--keep", action="store_true", help="keep the temporary trial directories")
    args = parser.parse_args()
    args.skills_dir = os.path.abspath(args.skills_dir)
    if args.instructions:
        args.instructions = os.path.abspath(args.instructions)
    if args.protocol:
        args.protocol = os.path.abspath(args.protocol)

    scenario_dir = os.path.join(HERE, "scenarios")
    paths = sorted(os.path.join(scenario_dir, f) for f in os.listdir(scenario_dir) if f.endswith(".json"))
    scenarios = [load_scenario(p) for p in paths]
    if args.names:
        scenarios = [s for s in scenarios if s["name"] in args.names]
        missing = set(args.names) - {s["name"] for s in scenarios}
        if missing:
            sys.exit(f"unknown scenarios: {', '.join(sorted(missing))}")
    run_id = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    run_dir = os.path.join(args.out, run_id)
    jobs = []
    for sc in scenarios:
        for rep in range(args.repeat):
            out_dir = os.path.join(run_dir, sc["name"] + (f"-r{rep + 1}" if args.repeat > 1 else ""))
            os.makedirs(out_dir, exist_ok=True)
            jobs.append((sc, out_dir))
    git = lambda *a: subprocess.run([REAL_GIT, "-C", REPO, *a], capture_output=True, text=True).stdout.strip()
    meta = {"run_id": run_id, "model": args.model, "skills_dir": args.skills_dir, "instructions": args.instructions, "protocol": args.protocol,
            "skills_rev": git("log", "-1", "--format=%h", "--", "skills"),
            "skills_dirty": bool(git("status", "--porcelain", "--", "skills")),
            "claude_version": subprocess.run([CLAUDE, "--version"], capture_output=True, text=True).stdout.strip(),
            "grader_version": grade.VERSION}
    t0 = time.time()
    records = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futures = {pool.submit(run_trial, sc, args, out_dir): out_dir for sc, out_dir in jobs}
        for future in concurrent.futures.as_completed(futures):
            rec = future.result()
            records.append(rec)
            status = "ERROR" if rec.get("harness_error") else ("PASS" if rec.get("pass") else "FAIL")
            print(f"{status:5} {os.path.basename(futures[future]):30} {rec.get('cost_usd') or 0:6.2f} USD {rec.get('wall_s', '?')}s", flush=True)
    meta["wall_s"] = round(time.time() - t0, 1)
    meta["cost_usd"] = round(sum(r.get("cost_usd") or 0 for r in records), 4)
    summary = {"meta": meta, "records": sorted(records, key=lambda r: os.path.basename(r["out_dir"]))}
    with open(os.path.join(run_dir, "summary.json"), "w") as fh:
        json.dump(summary, fh, indent=2)
    with open(os.path.join(run_dir, "summary.md"), "w") as fh:
        fh.write(grade.summary_markdown(summary))
    print(f"\n{run_dir}/summary.md  total {meta['cost_usd']:.2f} USD  wall {meta['wall_s']}s")


if __name__ == "__main__":
    main()
