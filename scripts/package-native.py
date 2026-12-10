#!/usr/bin/env python3
"""Assemble and verify wt's immutable native release assets.

`cargo xtask release` packages and checks a release on the release machine;
the Native release workflow verifies the uploaded draft with `verify` before
it publishes. RELEASE_TARGETS is the one list of what a release publishes:
the manifest refuses any other set, and installers and the updater read the
set from the manifest, so they cannot disagree with it.
"""

import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile

# Every target wt builds and its end-to-end checks package fixtures for.
TARGETS = {
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
}
# The targets a release publishes. Linux is built and tested in CI but not
# released; adding a target here makes every release require its archive.
RELEASE_TARGETS = {"aarch64-apple-darwin"}

# How each target's executables begin: Mach-O 64-bit or ELF 64-bit
# little-endian, and the CPU type the header names.
EXECUTABLE_HEADERS = {
    "aarch64-apple-darwin": (b"\xcf\xfa\xed\xfe", 4, (0x0100000C).to_bytes(4, "little")),
    "aarch64-unknown-linux-gnu": (b"\x7fELF\x02\x01", 18, (183).to_bytes(2, "little")),
    "x86_64-unknown-linux-gnu": (b"\x7fELF\x02\x01", 18, (62).to_bytes(2, "little")),
}
ARCHIVE_MEMBERS = ("wt", "wt-launcher", "wt-build-info.json")


def identity(release, build_id, target=None):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]*", release):
        raise ValueError("release must be a safe, nonempty filename component")
    if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", build_id):
        raise ValueError("build ID must be the complete Git commit SHA")
    if target is not None and target not in TARGETS:
        raise ValueError(f"unsupported native release target: {target}")


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            value.update(chunk)
    return value.hexdigest()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def package(args):
    identity(args.release, args.build_id, args.target)
    binary = args.bin_dir.resolve() / "wt"
    launcher = args.bin_dir.resolve() / "wt-launcher"
    if not launcher.is_file():
        raise ValueError("the stable wt-launcher binary was not built")
    probe = subprocess.run([str(binary), "--_boot-probe"], capture_output=True, timeout=20, check=True)
    expected = f"wt-build-id:{args.build_id}:{args.target}\n".encode()
    if probe.stdout != expected:
        raise ValueError(f"binary probe disagrees with requested release identity: {probe.stdout!r}")
    args.output.mkdir(parents=True, exist_ok=True)
    stem = f"wt-{args.release}-{args.target}"
    archive = args.output / f"{stem}.tar.gz"
    build_info = json.dumps({"schema_version": 1, "release_version": args.release,
                             "build_id": args.build_id, "target": args.target}, sort_keys=True).encode()
    epoch = int(os.environ.get("SOURCE_DATE_EPOCH", "0"))
    # Stable member ordering/permissions/ownership/timestamps produce the same
    # archive for the same binaries, independent of runner/user paths.
    with archive.open("wb") as output:
        with gzip.GzipFile(filename="", mode="wb", fileobj=output, mtime=epoch) as compressed:
            with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for name, source, mode in [("wt", binary, 0o755), ("wt-launcher", launcher, 0o755),
                                           ("wt-build-info.json", build_info, 0o644)]:
                    data = source.read_bytes() if isinstance(source, Path) else source
                    member = tarfile.TarInfo(f"{stem}/{name}")
                    member.mode, member.mtime, member.size = mode, epoch, len(data)
                    tar.addfile(member, io.BytesIO(data))
    artifact = {"target": args.target, "filename": archive.name, "size": archive.stat().st_size,
                "sha256": digest(archive)}
    write_json(args.output / f"{stem}.artifact.json", {"schema_version": 1, "release_version": args.release,
                                                    "build_id": args.build_id, "artifact": artifact})
    print(archive)


def manifest(args):
    identity(args.release, args.build_id)
    artifacts = []
    seen = set()
    for sidecar in sorted(args.output.glob("*.artifact.json")):
        value = json.loads(sidecar.read_text())
        if (value.get("schema_version"), value.get("release_version"), value.get("build_id")) != (1, args.release, args.build_id):
            raise ValueError(f"mixed release identity in {sidecar.name}")
        artifact = value["artifact"]
        target = artifact["target"]
        identity(args.release, args.build_id, target)
        if target in seen:
            raise ValueError(f"duplicate artifact target {target}")
        seen.add(target)
        expected_name = f"wt-{args.release}-{target}.tar.gz"
        if artifact["filename"] != expected_name:
            raise ValueError(f"unexpected archive filename for {target}")
        archive = args.output / expected_name
        if artifact["size"] != archive.stat().st_size or artifact["sha256"] != digest(archive):
            raise ValueError(f"archive no longer matches sidecar: {expected_name}")
        artifacts.append(artifact)
    if seen != RELEASE_TARGETS:
        raise ValueError(f"release target set is not {sorted(RELEASE_TARGETS)}: "
                         f"missing {sorted(RELEASE_TARGETS - seen)}, unexpected {sorted(seen - RELEASE_TARGETS)}")
    write_json(args.output / "wt-release.json", {"schema_version": 1, "release_version": args.release,
                                               "build_id": args.build_id, "artifacts": artifacts})
    checksums = "".join(f"{a['sha256']}  {a['filename']}\n" for a in artifacts)
    if getattr(args, "installer", None) is not None:
        installer = args.output / "install.sh"
        shutil.copyfile(args.installer, installer)
        checksums += f"{digest(installer)}  install.sh\n"
    (args.output / "SHA256SUMS").write_text(checksums)
    print(args.output / "wt-release.json")


def executable_matches(data, target):
    magic, offset, cpu = EXECUTABLE_HEADERS[target]
    return data.startswith(magic) and data[offset:offset + len(cpu)] == cpu


def verify(args):
    """Check a downloaded release directory without running its binaries.

    A runner of another platform cannot execute them, so the binary's identity
    is read, not probed: its executable header must be the target's, and it
    must contain the build ID and target its boot probe prints (`package`
    probed the binary itself before it was archived). This does not prove the
    binary runs.
    """
    identity(args.release, args.build_id)
    value = json.loads((args.dir / "wt-release.json").read_text())
    if (value.get("schema_version"), value.get("release_version"), value.get("build_id")) != (1, args.release, args.build_id):
        raise ValueError("wt-release.json names another release or build")
    artifacts = {artifact["target"]: artifact for artifact in value["artifacts"]}
    if len(artifacts) != len(value["artifacts"]) or set(artifacts) != RELEASE_TARGETS:
        raise ValueError(f"wt-release.json publishes {sorted(artifacts)}, not {sorted(RELEASE_TARGETS)}")
    expected_files = {"wt-release.json", "SHA256SUMS", "install.sh"}
    checksums = ""
    for target, artifact in sorted(artifacts.items()):
        stem = f"wt-{args.release}-{target}"
        if artifact["filename"] != f"{stem}.tar.gz":
            raise ValueError(f"unexpected archive filename for {target}")
        archive = args.dir / artifact["filename"]
        expected_files.add(archive.name)
        if artifact["size"] != archive.stat().st_size or artifact["sha256"] != digest(archive):
            raise ValueError(f"{archive.name} does not match wt-release.json")
        checksums += f"{artifact['sha256']}  {archive.name}\n"
        with tarfile.open(archive, "r:gz") as tar:
            members = tar.getmembers()
            if [member.name for member in members] != [f"{stem}/{name}" for name in ARCHIVE_MEMBERS] or \
                    not all(member.isfile() for member in members):
                raise ValueError(f"{archive.name} does not hold exactly {', '.join(ARCHIVE_MEMBERS)}")
            app, launcher, info = (tar.extractfile(member).read() for member in members)
        if json.loads(info) != {"schema_version": 1, "release_version": args.release,
                                "build_id": args.build_id, "target": target}:
            raise ValueError(f"{archive.name} build info names another release, build or target")
        for name, data in (("wt", app), ("wt-launcher", launcher)):
            if not executable_matches(data, target):
                raise ValueError(f"{archive.name}: {name} is not a {target} executable")
        if args.build_id.encode() not in app or target.encode() not in app:
            raise ValueError(f"{archive.name}: wt does not carry build {args.build_id} for {target}")
    installer = args.dir / "install.sh"
    if installer.read_bytes() != args.installer.read_bytes():
        raise ValueError("install.sh differs from the release commit's scripts/install.sh")
    checksums += f"{digest(installer)}  install.sh\n"
    if (args.dir / "SHA256SUMS").read_text() != checksums:
        raise ValueError("SHA256SUMS does not list exactly the archives and installer")
    present = {path.name for path in args.dir.iterdir()}
    if present != expected_files:
        raise ValueError(f"release assets differ: missing {sorted(expected_files - present)}, "
                         f"unexpected {sorted(present - expected_files)}")
    print(f"{args.release}: {', '.join(sorted(artifacts))} verified for {args.build_id}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)
    subcommands.add_parser("targets", help="print the targets a release publishes, one per line")
    check = subcommands.add_parser("verify", help="check a downloaded release without running it")
    check.add_argument("--release", required=True)
    check.add_argument("--build-id", required=True)
    check.add_argument("--dir", type=Path, required=True)
    check.add_argument("--installer", type=Path, required=True)
    for name in ("package", "manifest"):
        command = subcommands.add_parser(name)
        command.add_argument("--release", required=True)
        command.add_argument("--build-id", required=True)
        command.add_argument("--output", type=Path, required=True)
        if name == "package":
            command.add_argument("--target", required=True, choices=sorted(TARGETS))
            command.add_argument("--bin-dir", type=Path, required=True)
        else:
            command.add_argument("--installer", type=Path)
    args = parser.parse_args()
    if args.command == "targets":
        print("\n".join(sorted(RELEASE_TARGETS)))
        return
    {"package": package, "manifest": manifest, "verify": verify}[args.command](args)


if __name__ == "__main__":
    main()
