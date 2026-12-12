#!/usr/bin/env python3
"""Exercise the release artifact trust boundary using isolated payloads."""
import argparse
import importlib.util
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location("packaging", Path(__file__).with_name("package-native.py"))
packaging = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packaging)
SHA = "a" * 40


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="wt-package-test-")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        (self.bin / "wt-launcher").write_bytes(b"isolated launcher payload")

    def args(self, target):
        executable = self.bin / "wt"
        executable.write_text(f"#!/bin/sh\nprintf '%s\\n' 'wt-build-id:{SHA}:{target}'\n")
        executable.chmod(0o755)
        return argparse.Namespace(release="v0.0.1", build_id=SHA, target=target,
                                  bin_dir=self.bin, output=self.root / "dist")

    def test_every_buildable_target_packages_reproducibly(self):
        for target in sorted(packaging.RELEASE_TARGETS):
            args = self.args(target)
            packaging.package(args)
            archive = next(args.output.glob(f"*-{target}.tar.gz"))
            before = archive.read_bytes()
            packaging.package(args)
            self.assertEqual(before, archive.read_bytes())
            with tarfile.open(archive) as tar:
                self.assertEqual([member.name.rsplit("/", 1)[-1] for member in tar],
                                 ["wt", "wt-launcher", "wt-build-info.json"])
                info = json.load(tar.extractfile(tar.getmembers()[-1]))
                self.assertEqual(info["build_id"], SHA)
                self.assertEqual(info["target"], target)

    def release(self, app=None):
        """A packaged release of RELEASE_TARGETS whose binaries are headers
        and identity text rather than programs, as verify reads them."""
        args = self.args("aarch64-apple-darwin")
        for target in sorted(packaging.RELEASE_TARGETS):
            magic, offset, cpu = packaging.EXECUTABLE_HEADERS[target]
            header = magic.ljust(offset, b"\0") + cpu
            (self.bin / "wt").write_bytes(app or header + f"\0{SHA}\0{target}\0".encode())
            (self.bin / "wt-launcher").write_bytes(header + b"\0launcher")
            probe = mock.Mock(stdout=f"wt-build-id:{SHA}:{target}\n".encode())
            with mock.patch.object(packaging.subprocess, "run", return_value=probe):
                args.target = target
                packaging.package(args)
        args.installer = self.root / "install-source.sh"
        args.installer.write_text("#!/bin/sh\necho fixture\n")
        packaging.manifest(args)
        for sidecar in args.output.glob("*.artifact.json"):
            sidecar.unlink()
        return argparse.Namespace(release=args.release, build_id=SHA, dir=args.output,
                                  installer=args.installer)

    def test_published_release_holds_exactly_the_release_targets_and_verifies(self):
        verify = self.release()
        result = json.loads((verify.dir / "wt-release.json").read_text())
        self.assertEqual({artifact["target"] for artifact in result["artifacts"]},
                         packaging.RELEASE_TARGETS)
        installer = verify.dir / "install.sh"
        self.assertEqual(installer.read_bytes(), verify.installer.read_bytes())
        self.assertIn(f"{packaging.digest(installer)}  install.sh\n",
                      (verify.dir / "SHA256SUMS").read_text())
        packaging.verify(verify)

    def test_verify_refuses_another_build_a_changed_asset_or_an_extra_file(self):
        verify = self.release()
        other = argparse.Namespace(**{**vars(verify), "build_id": "b" * 40})
        with self.assertRaisesRegex(ValueError, "another release or build"):
            packaging.verify(other)
        (verify.dir / "notes.txt").write_text("extra")
        with self.assertRaisesRegex(ValueError, "unexpected \\['notes.txt'\\]"):
            packaging.verify(verify)
        (verify.dir / "notes.txt").unlink()
        installer = verify.dir / "install.sh"
        installer.write_text(installer.read_text() + "# changed\n")
        with self.assertRaisesRegex(ValueError, "install.sh differs"):
            packaging.verify(verify)

    def test_verify_reads_the_binary_identity_without_running_it(self):
        verify = self.release(app=b"#!/bin/sh\n" + SHA.encode())
        with self.assertRaisesRegex(ValueError, "is not a aarch64-apple-darwin executable"):
            packaging.verify(verify)
        magic, offset, cpu = packaging.EXECUTABLE_HEADERS["aarch64-apple-darwin"]
        self.directory.cleanup()
        self.setUp()
        verify = self.release(app=magic.ljust(offset, b"\0") + cpu + b"\0" + b"c" * 40)
        with self.assertRaisesRegex(ValueError, "does not carry build"):
            packaging.verify(verify)

    def test_missing_extra_and_changed_archives_never_publish_manifest(self):
        args = self.args("aarch64-apple-darwin")
        args.output.mkdir()
        with self.assertRaisesRegex(ValueError, "missing \\['aarch64-apple-darwin'\\]"):
            packaging.manifest(args)
        packaging.package(args)
        sidecar = next(args.output.glob("*.artifact.json"))
        extra = json.loads(sidecar.read_text())
        extra["artifact"]["target"] = "x86_64-unknown-linux-gnu"
        (args.output / "extra.artifact.json").write_text(json.dumps(extra))
        with self.assertRaisesRegex(ValueError, "unsupported native release target"):
            packaging.manifest(args)
        (args.output / "extra.artifact.json").unlink()
        archive = next(args.output.glob("*.tar.gz"))
        archive.write_bytes(archive.read_bytes() + b"changed")
        with self.assertRaisesRegex(ValueError, "no longer matches"):
            packaging.manifest(args)
        self.assertFalse((args.output / "wt-release.json").exists())

    def test_binary_with_wrong_embedded_identity_is_rejected(self):
        args = self.args("aarch64-apple-darwin")
        args.build_id = "b" * 40
        with self.assertRaisesRegex(ValueError, "disagrees"):
            packaging.package(args)
        self.assertFalse(args.output.exists())

    def test_release_metadata_cannot_escape_output_directory(self):
        args = self.args("aarch64-apple-darwin")
        args.release = "../outside"
        with self.assertRaises(ValueError):
            packaging.package(args)
        args.release = "valid"
        args.build_id = "shortsha"
        with self.assertRaises(ValueError):
            packaging.package(args)


if __name__ == "__main__":
    unittest.main()
