#!/usr/bin/env python3
"""Publish the draft release `cargo xtask release` uploaded, after verifying it.

The draft's assets are checked in dist/ by `package-native.py verify` before
this runs. Publishing edits that draft in place: nothing is uploaded here, so
the published assets are exactly the verified ones.
"""
import json
import os
from pathlib import Path
import subprocess
import tempfile

release = os.environ["RELEASE_VERSION"]
build = os.environ["WT_BUILD_ID"]
draft = json.loads(subprocess.run(
    ["gh", "release", "view", release, "--json", "isDraft,targetCommitish,assets"],
    check=True, capture_output=True, text=True).stdout)
if not draft["isDraft"]:
    raise SystemExit(f"{release} is already published")
if draft["targetCommitish"] != build:
    raise SystemExit(f"the {release} draft targets {draft['targetCommitish']}, not {build}")
uploaded = sorted(asset["name"] for asset in draft["assets"])
verified = sorted(path.name for path in Path("dist").iterdir())
if uploaded != verified:
    raise SystemExit(f"the draft's assets changed after verification: {uploaded} != {verified}")

footer = (f"Native wt for Apple silicon macOS, built from `{build}`.\n\n"
          "Downloads are verified against `wt-release.json` and `SHA256SUMS`.\n")
with tempfile.TemporaryDirectory(prefix="wt-release-") as scratch:
    notes = Path(scratch) / "notes.md"
    # Written by release-notes.py from every commit since the previous release.
    # Missing or unreadable notes never stop a publication.
    try:
        drafted = json.loads(Path(os.environ["RELEASE_NOTES"]).read_text())
        title, summary = str(drafted["title"]).strip(), str(drafted["notes"]).strip()
    except (KeyError, OSError, ValueError, TypeError):
        title = summary = ""
    notes.write_text(f"{summary}\n\n---\n{footer}" if summary else footer)
    heading = f"wt {release}: {title}" if title else f"wt {release}"
    # Publishing makes the release immutable: its assets and tag are fixed.
    subprocess.run(["gh", "release", "edit", release, "--verify-tag", "--draft=false",
                    "--latest", "--title", heading, "--notes-file", str(notes)], check=True)
print(f"published {release}")
