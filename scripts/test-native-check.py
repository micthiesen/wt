#!/usr/bin/env python3
"""Unit tests for the shared native check command; no native processes run."""

import importlib.util
import json
import re
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

spec = importlib.util.spec_from_file_location("native_check", Path(__file__).with_name("native-check.py"))
runner = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = runner
spec.loader.exec_module(runner)

import native_expect as expect

ui_spec = importlib.util.spec_from_file_location("native_ui_check", Path(__file__).with_name("native-ui-check.py"))
ui = importlib.util.module_from_spec(ui_spec)
ui_spec.loader.exec_module(ui)


class AnsiScreenTests(unittest.TestCase):
    def test_startup_waits_for_initial_metadata_sample_not_visible_titles(self):
        # CI capture: titles and a blank refresh gutter preceded the first
        # fingerprint by ~1s. Its legitimate refresh was misclassified as idle.
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "wt-native.log"
            registered = {"target": "wt_sources::freshness", "fields": {
                "message": "filesystem watches registered", "paths": 9}}
            baseline = {"target": "wt_sources::freshness", "fields": {
                "message": "filesystem scan", "entries": 69, "changed": "[]"}}
            log.write_text(json.dumps(registered) + "\n")
            self.assertFalse(ui.startup_metadata_sample_seen([log]))
            log.write_text(json.dumps(registered) + "\n" + json.dumps(baseline)[:40])
            self.assertFalse(ui.startup_metadata_sample_seen([log]))
            log.write_text(json.dumps(registered) + "\n" + json.dumps(baseline) + "\n")
            self.assertTrue(ui.startup_metadata_sample_seen([log]))
        screen = ui.AnsiScreen()
        # Exact refresh-gutter patch from the failed macOS artifact. This must
        # remain forbidden during idle; readiness moves the sample after it.
        patch = (b"\x1b[2;13H\x1b[38;2;116;123;138;48;2;27;29;35m "
                 + "↻".encode() + b"\x1b[38;2;59;66;82;48;2;27;29;35m \x1b[?25l")
        with self.assertRaisesRegex(AssertionError, "non-clock"):
            ui.assert_idle_frames(screen, patch)

    def test_idle_accepts_only_bounded_real_age_ticks(self):
        def fixture(age):
            screen = ui.AnsiScreen(rows=2, columns=80)
            screen.feed(f"│ git committed {age} · created {age} · tail".ljust(79).encode() + "│".encode())
            return screen

        def frame(committed, created, tail="tail"):
            return b"\x1b[1;1H" + f"│ git committed {committed} · created {created} · {tail}".ljust(79).encode() + "│".encode() + b"\x1b[?25l"

        ui.assert_idle_frames(fixture("9s"), b"")
        ui.assert_idle_frames(fixture("9s"), frame("10s", "9s") + frame("10s", "10s"))
        ui.assert_idle_frames(fixture("59s"), frame("1m", "1m"))
        for output in [frame("9s", "9s"), frame("10s", "9s") * 2,
                       frame("10s", "9s") + frame("11s", "9s"),
                       frame("11s", "9s"), frame("10s", "9s", "changed"),
                       b"\x1b[2;1Hunrelated\x1b[?25l", b"\x1b[1;1Hpartial"]:
            with self.subTest(output=output), self.assertRaises(AssertionError):
                ui.assert_idle_frames(fixture("9s"), output)

    def test_creation_differential_frames_reuse_existing_characters(self):
        screen = ui.AnsiScreen(rows=3, columns=60)
        screen.feed(b"\x1b[2;3HWorking\xe2\x80\xa6")
        self.assertTrue(screen.contains("Working"))
        # The next draw reuses 'Work'. The final draw also preserves matching
        # cells, so neither frame contains the complete visible sentence.
        screen.feed(b"\x1b[2;7Htree is still being created")
        self.assertTrue(screen.contains("Worktree is still being created"))
        before = "".join(screen.cells[1])
        after = "  Created created-feedback".ljust(60)
        patch = b"".join(f"\x1b[2;{column + 1}H{new}".encode()
                         for column, (old, new) in enumerate(zip(before, after))
                         if old != new)
        self.assertNotIn(b"Created created-feedback", patch)
        screen.feed(patch)
        self.assertTrue(screen.contains("Created created-feedback"))
        self.assertFalse(screen.contains("Worktree is still being created"))
        screen.feed(b"\x1b[2;3H\x1b[2K")
        self.assertFalse(screen.contains("Created created-feedback"))

    def test_search_reads_the_issued_id_from_a_toast(self):
        screen = ui.AnsiScreen(rows=2, columns=60)
        screen.feed(b"\x1b[1;3HCreated 4E bench-002-task-1")
        self.assertEqual(screen.search(expect.created("bench-002-task-")).group(1), "4E")
        self.assertIsNone(screen.search(expect.created("created-feedback")))
        # O, I, L, 0 and 1 are never issued.
        screen.feed(b"\x1b[1;3HCreated O1 created-feedback")
        self.assertIsNone(screen.search(expect.created("created-feedback")))

    def test_chunked_utf8_glyph_does_not_shift_ascii_cells(self):
        screen = ui.AnsiScreen(rows=2, columns=30)
        data = "⠋ Working…".encode()
        for byte in data:
            screen.feed(bytes([byte]))
        self.assertEqual(screen.column, 10)
        screen.feed(b"\x1b[1;3HCreated\x1b[K")
        self.assertTrue(screen.text().startswith("⠋ Created".encode()))

    def test_wide_and_combining_cells_and_overwriting_continuation(self):
        screen = ui.AnsiScreen(rows=2, columns=20)
        screen.feed("界e\u0301 done".encode())
        self.assertEqual(screen.column, 8)
        self.assertEqual(screen.cells[0][:4], ["界", "", "e\u0301", " "])
        screen.feed(b"\x1b[1;5HDone")
        self.assertTrue(screen.text().startswith("界e\u0301 Done".encode()))
        screen.feed(b"\x1b[1;2HX")
        self.assertTrue(screen.text().startswith(" Xe\u0301 Done".encode()))

    def test_erase_screen_preserves_cursor_and_erase_line_clears_whole_line(self):
        screen = ui.AnsiScreen(rows=3, columns=20)
        screen.feed(b"old\x1b[2;6H\x1b[2Jnew")
        self.assertEqual((screen.row, screen.column), (1, 8))
        self.assertEqual(screen.cells[0], [" "] * 20)
        self.assertEqual("".join(screen.cells[1]), "     new            ")
        screen.feed(b"\x1b[2;7H\x1b[2KX")
        self.assertEqual("".join(screen.cells[1]), "      X             ")
        self.assertEqual((screen.row, screen.column), (1, 7))

    def test_styles_and_chunked_osc_do_not_become_text(self):
        screen = ui.AnsiScreen(rows=2, columns=20)
        for part in [b"\x1b]0;Working", b"\x1b", b"\\", b"\x1b[38;2;1;2;3", b"mReady\x1b[0m"]:
            screen.feed(part)
        self.assertTrue(screen.contains("Ready"))
        self.assertFalse(screen.contains("Working"))


class NativeCheckTests(unittest.TestCase):
    def test_complete_order_and_macos_only(self):
        checks = runner.plan(Path("/candidate/wt"), Path("/diagnostics"), "Darwin")
        expected = ["install", "ui", "ui", "ui", "session", "opencode", "lifecycle", "cleanup", "resource-cleanup", "dev",
                    "actions", "service", "service", "service", "command",
                    "ui", "ui", "web", "routines", "events"]
        self.assertEqual([check.args[1] for check in checks],
                         [f"scripts/native-{name}-check.py" for name in expected])
        self.assertEqual(checks[-1].args[1:], ("scripts/native-events-check.py", "--binary", "/candidate/wt"))
        for system in ("Linux", "Windows"):
            with self.assertRaises(ValueError):
                runner.plan(Path("wt"), Path("out"), system)

    def test_binary_environment_and_diagnostic_paths(self):
        checks = runner.plan(Path("/candidate path/wt"), Path("/diagnostic path"), "Darwin")
        self.assertEqual(checks[6].env, {"WT_NATIVE_BIN": "/candidate path/wt", "WT_GITHUB": "off"})
        self.assertEqual(checks[7].env["WT_NATIVE_BIN"], "/candidate path/wt")
        self.assertIn("--sections", checks[1].args)
        self.assertIn("--feeds", checks[1].args)
        self.assertIn("--create", checks[-5].args)
        self.assertIn("--removal", checks[-4].args)
        self.assertEqual(checks[3].args[-4:], ("--exit-signal", "TERM", "--output", "/diagnostic path/wt-native-signal"))
        for index, leaf in [(1, "ui"), (2, "ui-in-process"), (4, "session"), (5, "opencode"),
                            (10, "actions"), (15, "create"), (16, "removal")]:
            self.assertEqual(checks[index].args[-1], f"/diagnostic path/wt-native-{leaf}")

    def test_service_check_runs_as_independent_parts(self):
        checks = runner.plan(Path("/candidate path/wt"), Path("/diagnostic path"), "Darwin")
        service = [check for check in checks if check.args[1] == "scripts/native-service-check.py"]
        self.assertEqual([check.args[check.args.index("--part") + 1] for check in service],
                         ["boards", "update", "late-wake"])
        for check in service:
            part = check.args[check.args.index("--part") + 1]
            self.assertEqual(check.args[-2:], ("--output", f"/diagnostic path/wt-native-service-{part}"))
            self.assertIn("/candidate path/wt-launcher", check.args)
            self.assertFalse(check.exclusive)

    def test_only_liveness_also_runs_in_process(self):
        # Both board modes run one engine and differ only in how the board
        # attaches, which the liveness check covers.
        checks = runner.plan(Path("/candidate/wt"), Path("/diagnostics"), "Darwin")
        in_process = [check for check in checks if "--mode" in check.args]
        self.assertEqual([check.name for check in in_process],
                         ["terminal liveness and filesystem refresh (in-process)"])
        twin = in_process[0]
        self.assertEqual(twin.args[twin.args.index("--mode") + 1], "in-process")
        default = next(check for check in checks if check.name == "terminal liveness and filesystem refresh")
        self.assertEqual([arg for arg in twin.args if arg not in ("--mode", "in-process")][:-1], list(default.args[:-1]))
        self.assertTrue(twin.exclusive and default.exclusive)

    def test_a_check_that_leaves_a_service_running_fails(self):
        tokens = []

        def leaks(token):
            tokens.append(token)
            return {4242: "/candidate/wt service run"}

        result = runner.run_check(runner.Check("leaky", ("child",)), {},
                                  lambda args, **kwargs: subprocess.CompletedProcess(args, 0), leaks)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(tokens), 1)
        clean = runner.run_check(runner.Check("clean", ("child",)), {},
                                 lambda args, **kwargs: subprocess.CompletedProcess(args, 0), lambda token: {})
        self.assertEqual(clean.returncode, 0)

    def test_failure_stops_suite_and_inherits_streams_and_environment(self):
        calls = []

        def run(args, **kwargs):
            calls.append((args, kwargs))
            return subprocess.CompletedProcess(args, 23)

        checks = [runner.Check("failure", ("child",), {"WT_GITHUB": "off"}),
                  runner.Check("must not run", ("second",))]
        self.assertEqual(runner.run_checks(checks, {"WT_BUILD_ID": "a" * 40}, run), 23)
        self.assertEqual(len(calls), 1)
        env = calls[0][1].pop("env")
        self.assertEqual(calls[0][1], {"cwd": runner.ROOT, "check": False})
        # Each check gets its own tmux socket directory, removed afterwards.
        tmux_tmp = env.pop("TMUX_TMPDIR")
        self.assertRegex(env.pop("WT_NATIVE_CHECK"), "^[0-9a-f]{32}$")
        self.assertTrue(tmux_tmp.startswith("/tmp/wt-tmux-"))
        self.assertFalse(Path(tmux_tmp).exists())
        self.assertEqual(env, {"WT_BUILD_ID": "a" * 40, "WT_GITHUB": "off"})

    def test_checks_do_not_inherit_the_callers_wt_session(self):
        ambient = {"PATH": "/bin", "HOME": "/home/me", "WT_BUILD_ID": "a" * 40, "WT_LOG": "debug",
                   "WT_CONFIG": "/home/me/.config/wt/config.toml", "WT_REPO_CONFIG": "/home/me/app/.wt.toml",
                   "WT_AGENT": "wt", "WT_INSTALL_ROOT": "/home/me/.local/share/wt"}
        self.assertEqual(runner.check_environment(ambient),
                         {"PATH": "/bin", "HOME": "/home/me", "WT_BUILD_ID": "a" * 40, "WT_LOG": "debug"})

    def test_probe_requires_exact_candidate_identity(self):
        expected = "a" * 40
        for output, status, valid in [
            (f"wt-build-id:{expected}:test-target\n", 0, True),
            (f"wt-build-id:{'b' * 40}:test-target\n", 0, False),
            (f"wt-build-id:{expected}:test-target\n", 1, False),
            (f"wt-build-id:{expected}:\n", 0, False),
            ("malformed\n", 0, False),
        ]:
            def probe(args, **kwargs):
                self.assertEqual(args, ("/candidate/wt", "--_boot-probe"))
                self.assertEqual(kwargs["timeout"], 10)
                return subprocess.CompletedProcess(args, status, output, "")
            self.assertEqual(runner.verify_identity(Path("/candidate/wt"), expected, probe), valid)

    def test_probe_timeout_refuses_candidate(self):
        def probe(args, **kwargs):
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        self.assertFalse(runner.verify_identity(Path("/candidate/wt"), "a" * 40, probe))

    def test_missing_child_is_an_explicit_failure(self):
        def missing(*args, **kwargs):
            raise FileNotFoundError("missing executable")

        self.assertEqual(runner.run_checks([runner.Check("missing", ("missing",))], {}, missing), 127)

    def test_child_signal_is_a_failure(self):
        self.assertEqual(runner.run_checks([runner.Check("signal", ("child",))], {},
                         lambda args, **kwargs: subprocess.CompletedProcess(args, -15)), 143)

    def test_parallel_runs_exclusive_checks_last_and_reports_failure(self):
        import threading
        lock = threading.Lock()
        running, order = [], []
        exclusive_peak = [0]

        def run(args, **kwargs):
            with lock:
                running.append(args[0])
                order.append(args[0])
                if args[0].startswith("timing"):
                    # Exclusive checks never overlap a shared one.
                    self.assertTrue(all(name.startswith("timing") for name in running), running)
                    exclusive_peak[0] = max(exclusive_peak[0], len(running))
            try:
                time.sleep(0.02)
                return subprocess.CompletedProcess(args, 7 if args[0] == "bad" else 0, b"out\n")
            finally:
                with lock:
                    running.remove(args[0])

        checks = [runner.Check(name, (name,)) for name in ("a", "b", "c", "d")]
        checks += [runner.Check(name, (name,), exclusive=True) for name in ("timing-1", "timing-2", "timing-3")]
        for exclusive_jobs, peak in [(1, 1), (2, 2)]:
            order.clear()
            exclusive_peak[0] = 0
            self.assertEqual(runner.run_parallel(checks, {}, 3, run, exclusive_jobs=exclusive_jobs), 0)
            self.assertEqual(sorted(order[-3:]), ["timing-1", "timing-2", "timing-3"])
            self.assertEqual(exclusive_peak[0], peak)
        # A shared failure is reported and no exclusive check starts.
        order.clear()
        failing = [runner.Check("bad", ("bad",)), *checks]
        self.assertEqual(runner.run_parallel(failing, {}, 3, run), 7)
        self.assertFalse([name for name in order if name.startswith("timing")])

    def test_terminal_timing_checks_run_after_the_shared_ones(self):
        # The terminal checks assert responsiveness deadlines that more
        # parallel load would make flaky.
        checks = runner.plan(Path("/candidate/wt"), Path("/diagnostics"), "Darwin")
        self.assertEqual([check.name for check in checks if check.exclusive], [
            "terminal liveness and filesystem refresh",
            "terminal liveness and filesystem refresh (in-process)",
            "shutdown with Git children in flight",
            "terminal handoff and return",
            "optimistic creation and navigation",
            "overlapping removal and prompt responsiveness",
        ])


class ExpectTests(unittest.TestCase):
    def test_id_alphabet_is_wt_cores(self):
        source = (Path(__file__).parents[1] / "crates/wt-core/src/worktree_id.rs").read_text()
        declared = re.search(r'WORKTREE_ID_ALPHABET: &\[u8; \d+\] = b"([^"]+)"', source)
        self.assertEqual(declared.group(1), expect.ID_ALPHABET)


if __name__ == "__main__":
    unittest.main()
