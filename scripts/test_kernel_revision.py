# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

from contextlib import redirect_stderr, redirect_stdout
import io
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import kernel_revision as runner


class KernelRevisionTest(unittest.TestCase):
    def setUp(self):
        config = patch.dict(os.environ, {"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull})
        config.start()
        self.addCleanup(config.stop)
        for key in ("GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"):
            os.environ.pop(key, None)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.repo = self.root / "source"
        self.repo.mkdir()
        runner.git(self.repo, "init", "--quiet", "--template=")
        (self.repo / "tracked").write_text("committed\n")
        runner.git(self.repo, "add", "tracked")
        runner.git(
            self.repo, "-c", "user.name=Test", "-c", "user.email=test@example.com",
            "commit", "--quiet", "-m", "Record fixture.",
        )
        self.revision = runner.resolve(self.repo, "HEAD")

    def test_dirty_snapshot_keeps_original_index_and_paths(self):
        tracked = self.repo / "tracked"
        tracked.write_text("staged\n")
        runner.git(self.repo, "add", "tracked")
        tracked.write_text("working\n")
        visible = self.repo / "untracked"
        visible.write_text("new fixture\n")
        before = runner.git(self.repo, "status", "--porcelain")
        fingerprint = []
        for name in ("first", "second"):
            destination = self.root / name
            runner.checkout(self.repo, destination, self.revision)
            fingerprint.append(runner.dirty_snapshot(self.repo, destination, self.root / "report", []))
            self.assertEqual((destination / "tracked").read_text(), "working\n")
            self.assertEqual((destination / "untracked").read_text(), "new fixture\n")
            if name == "first":
                report = self.repo / "previous"
                report.mkdir()
                (report / "raw.jsonl").write_text("")
                runner.write_json(report / "metadata.json", {
                    "version": runner.SCHEMA, "started_at": "fixture",
                    "raw_sha256": runner.digest(b""),
                })
                self.assertEqual(set(runner.git(self.repo, "status", "--porcelain").splitlines()),
                                 {*before.splitlines(), b"?? previous/"})
                before = runner.git(self.repo, "status", "--porcelain")
        self.assertFalse((destination / "previous").exists())
        self.assertEqual(fingerprint[0], fingerprint[1])
        self.assertEqual(runner.git(self.repo, "status", "--porcelain"), before)
        self.assertEqual(runner.git(self.repo, "show", ":tracked"), b"staged\n")

    def test_previous_report_checks_both_file_types_before_reading(self):
        for kind in ("fifo", "symlink"):
            for name in ("metadata.json", "raw.jsonl"):
                with self.subTest(kind=kind, name=name):
                    report = self.root / f"{kind}-{name}"
                    report.mkdir()
                    (report / "raw.jsonl").write_bytes(b"")
                    runner.write_json(report / "metadata.json", {
                        "version": runner.SCHEMA, "started_at": "fixture",
                        "raw_sha256": runner.digest(b""),
                    })
                    path = report / name
                    target = path.rename(report / "original")
                    if kind == "fifo":
                        os.mkfifo(path)
                    else:
                        path.symlink_to(target)
                    unexpected = AssertionError("Previous report detection tried to read the files.")
                    with patch.object(Path, "read_bytes", side_effect=unexpected), \
                            patch.object(runner, "file_digest", side_effect=unexpected):
                        self.assertFalse(runner.previous_report(report))

    def test_dirty_snapshot_rejects_index_flags_that_hide_edits(self):
        (self.repo / "untracked").write_text("ordinary input")
        source = self.repo / "tracked"
        for flag in ("assume-unchanged", "skip-worktree"):
            with self.subTest(flag=flag):
                runner.git(self.repo, "update-index", f"--{flag}", "tracked")
                try:
                    source.write_text(f"edit hidden by {flag}")
                    original_index = runner.git(self.repo, "ls-files", "-v")
                    destination = self.root / flag
                    runner.checkout(self.repo, destination, self.revision)
                    with self.assertRaisesRegex(ValueError, flag):
                        runner.dirty_snapshot(self.repo, destination, self.root / "report", [])
                    self.assertEqual(source.read_text(), f"edit hidden by {flag}")
                    self.assertEqual(runner.git(self.repo, "ls-files", "-v"), original_index)
                    self.assertFalse((destination / "untracked").exists())
                finally:
                    runner.git(self.repo, "update-index", f"--no-{flag}", "tracked")
                    source.write_text("committed\n")

    def test_dirty_snapshot_keeps_internal_links_and_rejects_external_targets(self):
        external = self.root / "external"
        external.write_text("outside")
        link = self.repo / "dependency"
        link.symlink_to("tracked")

        def snapshot(name):
            destination = self.root / name
            runner.checkout(self.repo, destination, self.revision)
            return runner.dirty_snapshot(self.repo, destination, self.root / "report", [])

        first = snapshot("first")
        (self.repo / "tracked").write_text("different")
        self.assertNotEqual(first, snapshot("second"))
        link.unlink()
        link.symlink_to(external)
        with self.assertRaisesRegex(ValueError, "must stay inside the snapshot"):
            snapshot("untracked-external")
        runner.git(self.repo, "add", "dependency")
        with self.assertRaisesRegex(ValueError, "must stay inside the snapshot"):
            snapshot("tracked-external")
        self.assertEqual(external.read_text(), "outside")

    def test_dirty_snapshot_skips_an_interrupted_report_but_keeps_other_files(self):
        report = self.repo / "results"
        report.mkdir()
        (report / "user-file").write_text("local input")

        def snapshot(name):
            destination = self.root / name
            runner.checkout(self.repo, destination, self.revision)
            fingerprint = runner.dirty_snapshot(self.repo, destination, self.root / "new-report", [])
            self.assertEqual((destination / "results" / "user-file").read_text(), "local input")
            self.assertFalse((destination / "results" / "diagnostics.log").exists())
            return fingerprint

        before = snapshot("before")
        (report / runner.REPORT_MARKER).mkdir()
        (report / "diagnostics.log").write_text("Partial diagnostics")
        self.assertEqual(before, snapshot("after"))

    def test_dirty_compare_uses_canonical_tmpdir_and_lists_reserved_files(self):
        actual = self.root / "actual"
        actual.mkdir()
        alias = self.root / "alias"
        alias.symlink_to(actual, target_is_directory=True)
        previous = self.repo / "previous"
        previous.mkdir()
        (previous / runner.REPORT_MARKER).mkdir()
        (previous / "summary.md").write_text("Reserved report file")
        (previous / "input").write_text("Keep this file")
        out = self.repo / "new-report"
        args = runner.arguments({"fixture": "test"}, [
            "compare", "--suite", "fixture", "--case", "example", "--base", "HEAD",
            "--dirty", "--out", str(out),
        ])

        def build(source, *rest):
            if source.name == "after":
                self.assertEqual(source, source.resolve())
                self.assertEqual((source / "previous" / "input").read_text(), "Keep this file")
                self.assertFalse((source / "previous" / "summary.md").exists())
                raise KeyboardInterrupt
            return source / "binary", {}

        stderr = io.StringIO()
        with patch.dict(os.environ, {"TMPDIR": str(alias), "XDG_CACHE_HOME": str(self.root / "cache")}), \
                patch.object(tempfile, "tempdir", None), patch.object(runner, "build_suite", build), \
                redirect_stderr(stderr):
            self.assertEqual(runner.compare(args, self.repo, "test", lambda *_: [], None),
                             130, stderr.getvalue())
        metadata, _ = runner.load_report(out)
        self.assertIn("after build", metadata["reason"])
        self.assertIn("Excluded reserved report file previous/summary.md",
                      (out / "diagnostics.log").read_text())

    def test_compare_rejects_in_checkout_storage_for_clean_and_dirty_runs(self):
        for variable in ("XDG_CACHE_HOME", "TMPDIR"):
            with self.subTest(variable=variable):
                storage = self.repo / variable
                storage.mkdir()
                neighbor = storage / "input"
                neighbor.write_text("Keep this input")
                alias = self.root / variable
                alias.symlink_to(storage, target_is_directory=True)
                args = runner.arguments({"fixture": "test"}, [
                    "compare", "--suite", "fixture", "--case", "example", "--base", "HEAD",
                    "--dirty", "--out", str(self.root / f"{variable}-dirty-report"),
                ])
                environment = {"XDG_CACHE_HOME": str(self.root / "cache"), "TMPDIR": str(self.root)}
                environment[variable] = str(alias)

                with patch.dict(os.environ, environment), patch.object(tempfile, "tempdir", None), \
                        patch.object(runner, "build_suite", side_effect=KeyboardInterrupt) as build, \
                        redirect_stderr(io.StringIO()):
                    for dirty in (True, False):
                        with self.subTest(dirty=dirty):
                            args.dirty = dirty
                            args.out = self.root / f"{variable}-{dirty}-report"
                            with self.assertRaisesRegex(ValueError, f"Set {variable}.*outside the source checkout"):
                                runner.compare(args, self.repo, "test", lambda *_: [], None)
                            self.assertFalse(args.out.exists())
                            self.assertEqual(list(storage.iterdir()), [neighbor])
                            self.assertEqual(neighbor.read_text(), "Keep this input")
                            build.assert_not_called()

    def test_compare_binds_each_revision_to_its_physical_test(self):
        suite, fallback = "recon_filter_kernels", "splot_recon"
        selector = "recon/wiener_ns_luma/8bit/16x16"
        moved_test = "wienerns_filter::tests::kernel_timing_wiener_luma"
        out = self.root / "report"
        args = runner.arguments({suite: "reconstruction_filters"}, [
            "compare", "--suite", suite, "--case", selector, "--out", str(out), "--dirty",
            "--base", "HEAD",
        ])
        (self.repo / "tracked").write_text("changed fixture\n")
        actual_command = runner.command
        measured = []

        def command(argv, *args, **kwargs):
            if any(os.fspath(arg).endswith("/scripts/compare-kernels.py") for arg in argv):
                measured.append(argv)
                return 1, b"", b""
            return actual_command(argv, *args, **kwargs)

        def discover(binary, target, test, env, source, mode):
            self.assertEqual(env["SPLOT_KERNEL"], selector)
            if source.name == "after" and target == suite:
                return []
            name = moved_test if target == fallback else test
            return [{"suite": target, "selector": selector, "test": name, "descriptor": {"parity": True}}]

        with (patch.dict(os.environ, {"XDG_CACHE_HOME": str(self.root / "cache")}),
              patch.object(runner, "build_suite", return_value=(Path("/fake-binary"), {})),
              patch.object(runner, "check_builds"), patch.object(runner, "command", side_effect=command),
              redirect_stderr(io.StringIO())):
            self.assertEqual(runner.compare(args, self.repo, "reconstruction_filters", lambda *_: [],
                                            None, discover), 1)
        self.assertEqual(len(measured), 1, runner.load_report(out)[0].get("reason"))
        argv, = measured
        self.assertEqual(argv[argv.index("--suite") + 1], suite)
        self.assertEqual(argv[argv.index("--after-suite") + 1], fallback)
        self.assertEqual(argv[argv.index("--after-test") + 1], moved_test)

    def test_replay_flags_record_effective_backend(self):
        args = runner.arguments({"fixture": "test"}, [
            "compare", "--suite", "fixture", "--case", "example", "--out", "report",
            "--after-backend", "avx2",
        ])
        for environment, expected in (({}, "auto"), ({"SPLOT_SIMD": "neon"}, "neon")):
            with patch.dict(os.environ, environment, clear=True):
                flags = runner.comparison_flags(args)
                self.assertEqual(flags[flags.index("--before-backend") + 1], expected)
                self.assertEqual(flags[flags.index("--after-backend") + 1], "avx2")
                self.assertEqual(runner.options(args, None)["before_backend"], expected)

    def test_instruction_comparison_uses_the_recorded_client_after_replacement(self):
        client = self.repo / "client.so"
        client.write_bytes(b"selected client")
        out = self.root / "report"
        args = runner.arguments({"fixture": "test"}, [
            "compare", "--suite", "fixture", "--case", "example", "--out", str(out),
            "--instructions", str(client),
        ])
        command = runner.command
        sampled = []

        def run(argv, cwd, **kwargs):
            if "--instructions" not in argv:
                return command(argv, cwd, **kwargs)
            copy = Path(argv[argv.index("--instructions") + 1])
            self.assertNotEqual(copy, client)
            for replacement in (b"new client", b"another client"):
                client.write_bytes(replacement)
                sampled.append(runner.file_digest(copy))
            return 1, b"", b"End of test measurement."

        environment = {"XDG_CACHE_HOME": str(self.root / "cache")}
        with patch.dict(os.environ, environment), patch.object(runner, "command", side_effect=run), \
                patch.object(runner, "build_suite", return_value=(self.root / "binary", {})) as build, \
                patch.object(runner, "check_builds"), redirect_stderr(io.StringIO()):
            self.assertEqual(runner.compare(args, self.repo, "test", lambda *_: [], None), 1)
            metadata = runner.load((out / "metadata.json").read_text())
            expected = runner.digest(b"selected client")
            self.assertEqual(sampled, [expected, expected])
            self.assertEqual(metadata["measurement"]["instructions"], expected)
            self.assertIn(f"--instructions client.so --expect-client {expected}", (out / "replay.txt").read_text())
            args.out = self.root / "repeat"
            args.expect_client = expected
            self.assertEqual(runner.compare(args, self.repo, "test", lambda *_: [], None), 1)
            self.assertIn("does not match --expect-client", runner.load((args.out / "metadata.json").read_text())["reason"])
            build.assert_called_once()

    def test_cache_rejects_replaced_binary(self):
        entry = self.root / "cache"
        entry.mkdir()
        artifact = entry / "artifact"
        artifact.write_bytes(b"selected release binary")
        artifact.chmod(0o700)
        runner.write_json(entry / "build.json", {
            "key": "fixture",
            "binary_sha256": runner.file_digest(artifact), "dependency_features": {},
        })
        self.assertIsNotNone(runner.read_cache(entry, "fixture"))
        self.assertIsNone(runner.read_cache(entry, "other fixture"))
        artifact.write_bytes(b"stale release binary")
        self.assertIsNone(runner.read_cache(entry, "fixture"))

    def test_interruption_reports_failure_and_preserves_checkout(self):
        script = Path(runner.__file__).resolve()
        # Run a child that signals the wrapper while it waits on a build command.
        code = f"""
import os
from pathlib import Path
import sys
import time

sys.path.insert(0, {str(script.parent)!r})
import kernel_revision as runner

def build(*args):
    return [sys.executable, "-c",
        "import os, signal, time; os.kill(os.getppid(), signal.SIGTERM); time.sleep(20)"]

def interrupted_build(source, suite, test, argv, *args):
    runner.command(argv, source)

runner.build_suite = interrupted_build
sys.exit(runner.main(Path({str(self.repo)!r}), {{"fixture": "test"}}, build, None,
    ["compare", "--suite", "fixture", "--case", "example", "--out", {str(self.root / "report")!r}]))
"""
        result = subprocess.run(
            [sys.executable, "-c", code], capture_output=True, timeout=10,
            env={**os.environ, "XDG_CACHE_HOME": str(self.root / "cache"), "SPLOT_SIMD": "",
                 "LOGNAME": "interrupted", "HOSTNAME": "auto"},
        )
        self.assertEqual(result.returncode, 130, result.stderr.decode())
        metadata, rows = runner.load_report(self.root / "report")
        self.assertEqual((metadata["status"], rows), ("interrupted", []))
        self.assertIn("before build", metadata["reason"])
        self.assertIn("--before-backend auto --after-backend auto",
                      (self.root / "report" / "replay.txt").read_text())
        self.assertEqual(runner.git(self.repo, "status", "--porcelain"), b"")
        self.assertEqual(len(runner.git(self.repo, "worktree", "list").splitlines()), 1)

    def test_interruption_during_launch_reaps_child_before_unlocking(self):
        launch = subprocess.Popen
        stop = os.killpg
        for signum in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signum=signum):
                process = None

                def interrupted_launch(*args, **kwargs):
                    nonlocal process
                    process = launch(*args, **kwargs)
                    signal.raise_signal(signum)
                    return process

                def interrupted_cleanup(group, stop_signal):
                    self.assertEqual((group, stop_signal), (process.pid, signal.SIGKILL))
                    signal.raise_signal(signum)
                    stop(group, stop_signal)

                previous = signal.signal(signum, signal.default_int_handler)
                try:
                    with runner.locked_cache(self.root / "cache"):
                        with patch.object(runner.subprocess, "Popen", interrupted_launch), \
                                patch.object(runner.os, "killpg", interrupted_cleanup), \
                                self.assertRaises(KeyboardInterrupt):
                            runner.command([sys.executable, "-c", "import time; time.sleep(20)"], self.repo)
                        self.assertEqual(process.returncode, -signal.SIGKILL)
                    self.assertIs(signal.getsignal(signum), signal.default_int_handler)
                finally:
                    signal.signal(signum, previous)
                    if process is not None:
                        with process:
                            if process.poll() is None:
                                os.killpg(process.pid, signal.SIGKILL)

    def test_command_preserves_child_signal_mask(self):
        code = "import signal; print(' '.join(str(n) for n in sorted(signal.pthread_sigmask(signal.SIG_BLOCK, []))))"
        mask = sorted(signal.pthread_sigmask(signal.SIG_BLOCK, []))
        output = runner.command([sys.executable, "-c", code], self.repo)[1]
        self.assertEqual([int(value) for value in output.split()], mask)

    def test_cli_preserves_inherited_ignored_signals(self):
        code = ("import signal\n"
                "for n in (signal.SIGINT, signal.SIGTERM):\n"
                "    print(signal.getsignal(n) == signal.SIG_IGN)\n")

        def compare(*_):
            self.assertEqual(runner.command([sys.executable, "-c", code], self.repo)[1], b"True\nTrue\n")
            return 0

        previous = {n: signal.signal(n, signal.SIG_IGN) for n in (signal.SIGINT, signal.SIGTERM)}
        try:
            with patch.object(runner, "compare", compare):
                self.assertEqual(runner.main(self.repo, {"fixture": "test"}, None, None, [
                    "compare", "--suite", "fixture", "--case", "example", "--out", str(self.root / "out"),
                ]), 0)
        finally:
            for n, handler in previous.items():
                signal.signal(n, handler)

    def test_build_compatibility_and_redaction(self):
        build = dict.fromkeys((
            "rustc", "cargo", "profile", "profile_settings", "config_sha256", "lock_sha256",
            "environment", "target", "codegen_flags", "features", "dependency_features",
        ))
        runner.check_builds(build, {**build, "revision": self.revision, "binary_sha256": "new"})
        with self.assertRaisesRegex(ValueError, "differ in codegen_flags"):
            runner.check_builds(build, {**build, "codegen_flags": ["target-cpu=native"]})
        recon = dict(build, features=["default"], dependency_features=[])
        integration = dict(recon, dependency_features=[["path+$SOURCE/crates/splot-recon#0.4.0", [["default"]]]])
        runner.check_builds(integration, recon, "recon_filter_kernels", "splot_recon")
        with self.assertRaisesRegex(ValueError, "differ in dependency features"):
            runner.check_builds(integration, recon)
        integration["dependency_features"][0][1] = [["other"]]
        with self.assertRaisesRegex(ValueError, "differ in dependency features"):
            runner.check_builds(integration, recon, "recon_filter_kernels", "splot_recon")
        portable = runner.Portable(self.repo, self.root / "cache", self.root / "report", self.root)
        portable.private = {"user", "private.host", "auto", "complete", "cycles"}
        self.assertEqual(
            portable.text(f"{self.repo}/file /home/another/file user@private.host"),
            "$REPO/file $HOME/file <redacted>@<redacted>",
        )
        self.assertEqual(portable.value({
            "status": "complete", "suite": "auto", "selector": "auto",
            "contract": {"requested_policy": "auto"},
            "hardware": {"N": {"raw": "1;cycles;cpu_core/cycles/u"}},
            "executable": str(self.repo / "binary"), "reason": "Private user at private.host",
        }), {
            "status": "complete", "suite": "auto", "selector": "auto",
            "contract": {"requested_policy": "auto"},
            "hardware": {"N": {"raw": "1;cycles;cpu_core/cycles/u"}},
            "executable": "$REPO/binary", "reason": "Private <redacted> at <redacted>",
        })

    def test_offline_round_trip_and_invalid_records(self):
        from kernel_stats import order

        workloads = {
            side: {
                "suite": "fixture", "test": "test", "workload_id": "example",
                "selector": side, "requested_policy": "auto", "resolved_backend": "neon",
                "implementation": side, "production_dispatch": False,
                "input_fingerprint": "fnv1a64:0000000000000001",
                "descriptor": {"version": 1, "parity": True, "pixels_per_call": 4, "seed": 1},
            }
            for side in ("before", "after")
        }
        raw = []
        for pair in range(2):
            for position, side in enumerate(order(pair, False), 1):
                name = ("before", "after")[side]
                raw.append({
                    "schema_version": 1, "same_implementation": False, "case": "example",
                    "selector": name, "repeat": 1, "round": pair + 1, "position": position,
                    "side": name, "value": 2 - side, "unit": "ns/call", "calls": 10,
                    "contract": workloads[name], "batch_ns": [20 - 10 * side] * 9,
                })
        build = dict.fromkeys((
            "rustc", "cargo", "profile_settings", "config_sha256", "lock_sha256",
            "environment", "codegen_flags", "features", "dependency_features",
        ))
        build.update(revision=self.revision, binary_sha256="0" * 64, profile="release",
                     target="aarch64-apple-darwin")
        metadata = {
            "version": runner.SCHEMA, "status": "complete", "legacy": False,
            "builds": dict.fromkeys(workloads, build),
            "revisions": dict.fromkeys(workloads, self.revision), "workloads": workloads,
            "host": {"os": "Darwin", "release": "27.2", "arch": "arm64"},
            "measurement": {
                "suite": "fixture", "control": False, "pairs": 2, "repeats": 1,
                "perf_stat": False, "macos_counters": False, "instructions": None,
                "cpu_time": False, "before_case": "before", "after_case": "after",
                "before_backend": "auto", "after_backend": "auto",
            },
        }

        def save():
            records = "".join(runner.dump(row) + "\n" for row in raw).encode()
            (self.root / "raw.jsonl").write_bytes(records)
            runner.write_json(self.root / "metadata.json", {
                **metadata, "raw_sha256": runner.digest(records),
            })

        save()
        stored, rows = runner.load_report(self.root)
        markdown = runner.summary(stored, rows)
        self.assertIn("| example | ns/call | 2 | 1 | -50.00% |", markdown)
        self.assertIn("Fixture parity passed", markdown)
        self.assertIn("Mpx/s", markdown)
        saved = self.root / "summary.md"
        saved.write_text(markdown)
        stdout = io.StringIO()
        with redirect_stdout(stdout):
            runner.review([self.root])
        self.assertEqual(stdout.getvalue().encode(), saved.read_bytes())
        (self.root / "raw.jsonl").write_text("{}\n")
        with self.assertRaisesRegex(ValueError, "report digest"):
            runner.load_report(self.root)
        for record in raw:
            record["same_implementation"] = True
        save()
        with self.assertRaisesRegex(ValueError, "identity differs from report provenance"):
            runner.load_report(self.root)
        for record in raw:
            record["same_implementation"] = False
        metadata["measurement"]["before_backend"] = "neon"
        save()
        with self.assertRaisesRegex(ValueError, "suite or policy"):
            runner.load_report(self.root)
        workloads["before"]["requested_policy"] = "neon"
        save()
        runner.load_report(self.root)
        workloads["before"]["resolved_backend"] = "avx2"
        save()
        with self.assertRaisesRegex(ValueError, "suite or policy"):
            runner.load_report(self.root)
        workloads["before"].update(requested_policy="auto", resolved_backend="neon")
        metadata["measurement"]["before_backend"] = "auto"
        for kind, wrong_sample in (
            ("perf_stat", {"method": "macos_time_l"}),
            ("macos_counters", {"pmu": "cpu_core"}),
        ):
            metadata["measurement"][kind] = True
            for record in raw:
                record["hardware"] = {"delta": {"status": "unavailable", "reason": "Unavailable."}}
            save()
            self.assertEqual(runner.load_report(self.root)[1][0]["hardware"]["status"], "unavailable")
            raw[0]["hardware"]["N"] = wrong_sample
            save()
            with self.assertRaisesRegex(ValueError, "counter provider"):
                runner.load_report(self.root)
            metadata["measurement"][kind] = False
        for record in raw:
            del record["hardware"]
        raw[-1]["position"] = 1
        save()
        with self.assertRaises(ValueError):
            runner.load_report(self.root)
        with self.assertRaisesRegex(ValueError, "duplicate fields"):
            runner.load('{"round":1,"round":2}')

        raw[-1]["position"] = 2
        for workload in workloads.values():
            workload["implementation"] = "copy-only"
        workloads["after"]["requested_policy"] = "avx2"
        workloads["after"]["resolved_backend"] = "avx2"
        metadata["measurement"]["after_backend"] = "avx2"
        for recorded_same in (False, True):
            with self.subTest(recorded_same=recorded_same):
                for record in raw:
                    record["same_implementation"] = recorded_same
                save()
                self.assertEqual(runner.load_report(self.root)[1][0]["verdict"], "control")

        metadata["builds"]["after"] = {**build, "binary_sha256": "1" * 64}
        save()
        with self.assertRaisesRegex(ValueError, "identity differs from report provenance"):
            runner.load_report(self.root)


if __name__ == "__main__":
    unittest.main()
