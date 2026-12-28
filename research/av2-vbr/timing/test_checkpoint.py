# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Interrupt and resume locked score, probe and timing fixtures without launching a codec."""

import shutil
import sys
from unittest.mock import patch

import audit
import host
import latency
import native
import score
import setup_plan
import test_latency
import test_native
from native import campaign, digest, load


class RestartTests(test_native.TimingFixture):
    def setUp(self):
        super().setUp()
        self.enterContext(patch.object(native, "verify_build"))
        self.enterContext(patch.object(host, "inventory", return_value=self.info))
        self.state = {"ac": True, "governor": {"0": "performance"}}
        self.enterContext(patch.object(host, "conditions", return_value=self.state))
        self.setup = self.root / "plan"
        self.timed = self.setup / "timed"
        self.scores_root = self.setup / "scores"
        setup_plan.configure(dict(self.plan, **self.manifest), "development", "1T", self.setup)
        plan = self.setup / "plan.json"
        lock = ["--plan-sha256", digest(plan)]
        self.scoring = ["score.py", str(self.setup), *lock]
        self.timing = [
            "native.py",
            str(plan),
            str(self.setup / "campaign.json"),
            str(self.root),
            str(self.timed),
            *lock,
        ]
        self.trace = [
            "latency.py",
            str(self.root),
            "--plan-dir",
            str(self.setup),
            "--binding",
            "probe",
            *lock,
        ]
        self.probe = {
            "probe": str(self.video),
            "exe_sha256": self.exe,
            "instrumented_exe_sha256": digest(self.video),
            "revision": "1" * 40,
        }
        self.enterContext(patch.object(latency, "binding", return_value=self.probe))

    def invoke(self, script, command, *args):
        with patch.object(sys, "argv", [*command, *args]):
            script.main()

    def fake_score(self, params, folder, tools):
        shutil.copytree(self.root / folder.name, folder)

    def test_scoring_restart_preserves_partial_and_rechecks_raw_files(self):
        def stop(params, folder, tools):
            if folder.name == "b":
                folder.mkdir()
                (folder / "encode1.stderr").write_text("interrupted")
                raise KeyboardInterrupt
            self.fake_score(params, folder, tools)

        with (
            patch.object(campaign, "point", side_effect=stop),
            self.assertRaises(KeyboardInterrupt),
        ):
            self.invoke(score, self.scoring)
        lock = self.scores_root / ".score-checkpoints"
        self.assertTrue((lock / "a.done.json").exists())
        with patch.object(campaign, "point", side_effect=self.fake_score) as process:
            with self.assertRaisesRegex(ValueError, "restart-interrupted b"):
                self.invoke(score, self.scoring, "--resume")
            with self.assertRaisesRegex(ValueError, "exact unfinished"):
                self.invoke(score, self.scoring, "--resume", "--restart-interrupted", "a")
            process.assert_not_called()
            self.invoke(score, self.scoring, "--resume", "--restart-interrupted", "b")
            process.assert_called_once()
            self.assertEqual(process.call_args.args[1].name, "b")
            archived = list(lock.glob("interrupted-b-*/b/encode1.stderr"))
            self.assertEqual([p.read_text() for p in archived], ["interrupted"])
            self.invoke(score, self.scoring, "--resume")
            process.assert_called_once()
            (self.scores_root / "a/encode1.stderr").write_text("pass 1/2 changed pass 2/2")
            with self.assertRaisesRegex(ValueError, "changed checkpoint"):
                self.invoke(score, self.scoring, "--resume")
            process.assert_called_once()

    def test_failure_never_reclassified_as_interruption(self):
        with (
            patch.object(campaign, "point", side_effect=TimeoutError),
            self.assertRaises(TimeoutError),
        ):
            self.invoke(score, self.scoring)
        with (
            patch.object(campaign, "point") as process,
            self.assertRaisesRegex(ValueError, "failed unit"),
        ):
            self.invoke(score, self.scoring, "--resume", "--restart-interrupted", "a")
        process.assert_not_called()

    def test_resume_rejects_stale_locks_and_bad_exit_code(self):
        def stop(params, folder, tools):
            folder.mkdir()
            campaign.write_json(folder / "encode1.json", {"exit": 1})
            raise KeyboardInterrupt

        with (
            patch.object(campaign, "point", side_effect=stop),
            self.assertRaises(KeyboardInterrupt),
        ):
            self.invoke(score, self.scoring)
        with patch.object(campaign, "point") as process:
            for thing, field in ((self.state["governor"], "0"), (self.info, "microcode")):
                with (
                    patch.dict(thing, {field: "changed"}),
                    self.assertRaisesRegex(ValueError, "lock"),
                ):
                    self.invoke(score, self.scoring, "--resume")
            with (
                patch.object(native.frozen, "sources", return_value={}),
                self.assertRaisesRegex(ValueError, "lock"),
            ):
                self.invoke(score, self.scoring, "--resume")
            with self.assertRaisesRegex(ValueError, "explicit failure"):
                self.invoke(score, self.scoring, "--resume", "--restart-interrupted", "a")
            process.assert_not_called()

    def encode(self, *args):
        return test_native.TimingTests.fake(self, *args)

    def test_timing_restart_preserves_rejected_attempt_and_replays_accepted_pair(self):
        def stop(folder, *args):
            if folder.name.startswith("1-ab-1-"):
                raise KeyboardInterrupt
            row = self.encode(folder, *args)
            if folder.name.startswith("0-") and folder.name.endswith("-b"):
                row["cpu_s"] = 1.05
            return row

        with (
            patch.object(campaign, "encode", side_effect=stop),
            self.assertRaises(KeyboardInterrupt),
        ):
            self.invoke(native, self.timing)
        lock = self.timed / ".timing-checkpoints"
        first = digest(lock / "0-0.done.json")
        with patch.object(campaign, "encode", side_effect=self.encode) as process:
            with self.assertRaisesRegex(ValueError, "restart-interrupted 0-1"):
                self.invoke(native, self.timing, "--resume")
            process.assert_not_called()
            self.invoke(native, self.timing, "--resume", "--restart-interrupted", "0-1")
            self.assertEqual(process.call_count, 20)
            self.assertEqual(first, digest(lock / "0-0.done.json"))
            self.assertEqual(audit.audit(self.timed), 1)
            result = load(self.timed / "0/pair.json")
            self.assertEqual(len(result["attempts"]), 2)
            self.assertTrue(result["attempts"][0]["faults"])
            old = digest(self.timed / "summary.json")
            self.invoke(native, self.timing, "--resume")
            self.assertEqual(process.call_count, 20)
            self.assertEqual(old, digest(self.timed / "summary.json"))
            (self.timed / "0/1-aa-1-a/encode1.json").write_text("{}")
            with self.assertRaisesRegex(ValueError, "changed checkpoint"):
                self.invoke(native, self.timing, "--resume")
            self.assertEqual(process.call_count, 20)

    def test_reject_blocked_timing_pair(self):
        with (
            patch.object(campaign, "encode", side_effect=ValueError("rejected")),
            self.assertRaisesRegex(SystemExit, "Incomplete"),
        ):
            self.invoke(native, self.timing)
        with (
            patch.object(campaign, "encode") as process,
            self.assertRaisesRegex(ValueError, "blocked pair"),
        ):
            self.invoke(native, self.timing, "--resume")
        process.assert_not_called()

    def test_diagnostics_resume_only_on_identical_binding(self):
        def trace(*args):
            return test_latency.ProbeTests.fake(self, *args)

        def stop(*args):
            if args[1].parents[1].name == "b":
                raise KeyboardInterrupt
            return trace(*args)

        with (
            patch.object(latency.os, "sysconf", return_value=100),
            patch.object(latency, "time") as clock,
        ):

            def clocks():
                clock.monotonic_ns.side_effect = [0, test_latency.CLOCK["elapsed_ns"]] * 5
                clock.time_ns.side_effect = [
                    test_latency.LAUNCH,
                    test_latency.CLOCK["end_epoch_ns"],
                ] * 5

            clocks()
            with (
                patch.object(campaign, "run", side_effect=stop),
                self.assertRaises(KeyboardInterrupt),
            ):
                self.invoke(latency, self.trace)
            clocks()
            with patch.object(campaign, "run", side_effect=trace) as process:
                with (
                    patch.dict(self.probe, {"binding_sha256": "changed"}),
                    self.assertRaisesRegex(ValueError, "lock"),
                ):
                    self.invoke(latency, self.trace, "--resume")
                process.assert_not_called()
                self.invoke(latency, self.trace, "--resume", "--restart-interrupted", "b")
                self.assertEqual(process.call_count, 4)
                self.invoke(latency, self.trace, "--resume")
                self.assertEqual(process.call_count, 4)
                for name in "ab":
                    self.assertTrue((self.root / name / "latency.json").is_file())

    def stop_writing(self, name, parent):
        original = campaign.write_json

        def write(path, data):
            if path.name == name and path.parent.name == parent:
                raise KeyboardInterrupt
            original(path, data)

        return patch.object(campaign, "write_json", side_effect=write)

    def test_completed_trials_are_reduced_after_interrupted_publication(self):
        with (
            patch.object(campaign, "encode", side_effect=self.encode) as process,
            self.stop_writing("attempt-0.json", "0"),
            self.assertRaises(KeyboardInterrupt),
        ):
            self.invoke(native, self.timing)
        self.assertEqual(process.call_count, 20)
        with patch.object(campaign, "encode") as encoder:
            self.invoke(native, self.timing, "--resume")
            encoder.assert_not_called()
        self.assertEqual(audit.audit(self.timed), 1)
        self.assertFalse(any((self.timed / ".timing-checkpoints").glob("interrupted-*")))

    def test_completed_score_revalidated_after_interrupted_seal(self):
        with (
            patch.object(campaign, "point", side_effect=self.fake_score),
            self.stop_writing("b.done.json", ".score-checkpoints"),
            self.assertRaises(KeyboardInterrupt),
        ):
            self.invoke(score, self.scoring)
        with patch.object(campaign, "point") as encoder:
            self.invoke(score, self.scoring, "--resume")
            encoder.assert_not_called()
        self.assertTrue((self.scores_root / ".score-checkpoints/b.done.json").is_file())

    def test_completed_probe_recovered_before_timing(self):
        with (
            patch.object(latency.os, "sysconf", return_value=100),
            patch.object(latency, "time") as clock,
            patch.object(
                campaign, "run", side_effect=lambda *a: test_latency.ProbeTests.fake(self, *a)
            ),
            self.stop_writing("latency.json", "b"),
            self.assertRaises(KeyboardInterrupt),
        ):
            clock.monotonic_ns.side_effect = [0, test_latency.CLOCK["elapsed_ns"]] * 8
            clock.time_ns.side_effect = [
                test_latency.LAUNCH,
                test_latency.CLOCK["end_epoch_ns"],
            ] * 8
            self.invoke(latency, self.trace)
        with patch.object(campaign, "run") as process:
            with self.assertRaisesRegex(ValueError, "unfinished diagnostic"):
                self.invoke(native, self.timing, "--check-only")
            self.invoke(latency, self.trace, "--resume")
            self.invoke(latency, self.trace, "--audit")
            process.assert_not_called()
