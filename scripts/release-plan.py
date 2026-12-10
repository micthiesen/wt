#!/usr/bin/env python3
"""Resolve the release a Native release run publishes, from the tag it runs on.

The run is dispatched by `cargo xtask release` on the release tag, so the
checkout is the release commit. Anything else publishes nothing.
"""
import os
from pathlib import Path
import re
import subprocess

ref = os.environ["GITHUB_REF"]
release = ref.removeprefix("refs/tags/")
if not ref.startswith("refs/tags/") or not re.fullmatch(r"v\d+\.\d+\.\d+", release):
    raise SystemExit(f"Native release runs on a vX.Y.Z tag, not {ref}; dispatch it with --ref vX.Y.Z")
sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
    output.write(f"sha={sha}\nrelease={release}\n")
print(f"{release} from {sha}")
