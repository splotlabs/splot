# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

from contextlib import redirect_stdout
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import kernel_revision as runner


class KernelRevisionTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.repo = self.root / "source"
        self.repo.mkdir()
        runner.git(self.repo, "init", "--quiet")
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
            fingerprint.append(runner.dirty_snapshot(self.repo, destination, self.root / "report"))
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
            env={**os.environ, "XDG_CACHE_HOME": str(self.root / "cache")},
        )
        self.assertEqual(result.returncode, 130, result.stderr.decode())
        metadata, rows = runner.load_report(self.root / "report")
        self.assertEqual((metadata["status"], rows), ("interrupted", []))
        self.assertIn("before build", metadata["reason"])
        self.assertEqual(runner.git(self.repo, "status", "--porcelain"), b"")
        self.assertEqual(len(runner.git(self.repo, "worktree", "list").splitlines()), 1)

    def test_build_compatibility_and_redaction(self):
        build = dict.fromkeys((
            "rustc", "cargo", "profile", "profile_settings", "config_sha256", "lock_sha256",
            "environment", "target", "codegen_flags", "features", "dependency_features",
        ))
        runner.check_builds(build, {**build, "revision": self.revision, "binary_sha256": "new"})
        with self.assertRaisesRegex(ValueError, "differ in codegen_flags"):
            runner.check_builds(build, {**build, "codegen_flags": ["target-cpu=native"]})
        portable = runner.Portable(self.repo, self.root / "cache", self.root / "report", self.root)
        portable.private = {"user", "private.host"}
        self.assertEqual(
            portable.text(f"{self.repo}/file /home/another/file user@private.host"),
            "$REPO/file $HOME/file <redacted>@<redacted>",
        )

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
        metadata["measurement"]["before_backend"] = "auto"
        raw[-1]["position"] = 1
        save()
        with self.assertRaises(ValueError):
            runner.load_report(self.root)
        with self.assertRaisesRegex(ValueError, "duplicate fields"):
            runner.load('{"round":1,"round":2}')


if __name__ == "__main__":
    unittest.main()
