# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Check the Auto baseline files and measurement rules (ENC-PERF-HARNESS)."""

from argparse import Namespace
import hashlib
import io
import json
import math
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch

import auto_baseline as baseline


class Records(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "record"

    def check_failed_process(self, row, code):
        self.assertEqual((row["status"], row["failure"]), ("failed", "RuntimeError"))
        self.assertEqual(row["returncode"], code)
        self.assertGreater(row["process_ns"], 0)
        self.assertGreaterEqual(row["cpu_ns"], 0)
        self.assertGreaterEqual(row["peak_rss_bytes"], 0)

    def test_failed_encoder_records_its_exact_arguments_without_private_paths(self):
        media = self.path.parent / "private media"
        media.mkdir()
        (media / "call.y4m").touch()
        tool = media / "encoder"
        tool.write_text('#!/bin/sh\ntest -r "$2" && printf "%s\\n" "$0" "$@" >&2\nexit 1\n')
        tool.chmod(0o700)
        self.path.mkdir()
        args = Namespace(case="observer", input="call", media=media, threads=1, crf=30, repeat=0, profile=False)
        binaries = dict.fromkeys(("before", "after", "probe"), tool.resolve())
        samples = io.StringIO()
        with (patch.object(baseline, "snapshot", return_value={}),
              self.assertRaisesRegex(RuntimeError, r"Read encode\.log in the output directory\.")):
            baseline.batch(args, baseline.corpus.catalog(), binaries, {}, self.path, samples, io.StringIO(), io.StringIO())
        sample = json.loads(samples.getvalue())
        self.check_failed_process(sample, 1)
        self.assertEqual(sample["argv"][0], "./splot-before")
        self.assertEqual(sample["argv"], (self.path / "encode.log").read_text().splitlines())
        self.assertNotIn(str(media), samples.getvalue())

    def test_interrupt_preserves_the_failed_sample_and_propagates(self):
        args = Namespace(case="observer", input="call", media=self.path.parent, threads=1, crf=30,
                         repeat=0, profile=False)
        binaries = dict.fromkeys(("before", "after", "probe"), self.path.parent / "tool")
        for pair in (0, 1, -1):
            work = self.path / str(pair)
            work.mkdir(parents=True)
            samples = io.StringIO()
            variant = baseline.commands(args.case)[0]
            with (self.subTest(pair=pair), patch.object(baseline, "snapshot", return_value={}),
                  patch.object(baseline, "schedule", return_value=[(pair, variant)]),
                  patch.object(baseline, "profile" if pair < 0 else "measure", side_effect=KeyboardInterrupt),
                  self.assertRaises(KeyboardInterrupt)):
                baseline.batch(args, baseline.corpus.catalog(), binaries, {}, work, samples, io.StringIO(), io.StringIO())
            sample = json.loads(samples.getvalue())
            self.assertEqual((sample["status"], sample["failure"]), ("failed", "KeyboardInterrupt"))

    def test_partial_batch_keeps_the_encode_and_the_separate_decoder_result(self):
        media = self.path.parent
        source = media / "call.y4m"
        manifest = baseline.corpus.catalog()
        source.write_bytes(b"DKIF\x00\x00\x20\x00AV02" + bytes(20) + b"".join(
            struct.pack("<IQ", 1, i) + b"x" for i in range(manifest["frames"])))
        tool = media / "tool"
        args = Namespace(case="observer", input="call", media=media, threads=1, crf=30, repeat=0, profile=False)
        for failure, log in (("decode", "decode"), ("validate", "strict")):
            with self.subTest(failure=failure):
                work = self.path / failure
                work.mkdir(parents=True)
                tool.write_text(f'#!/bin/sh\nif [ "$1" = {failure} ]; then exit 2; fi\n'
                                'if [ "$1" = encode ]; then cp "$2" run.ivf; fi\n')
                tool.chmod(0o700)
                samples, checks = io.StringIO(), io.StringIO()
                snapshots = [{"concurrent": 0}, {"concurrent": 4}]
                with (patch.object(baseline, "snapshot", side_effect=snapshots),
                      patch.object(baseline, "schedule", return_value=[(1, baseline.commands(args.case)[0])]),
                      self.assertRaisesRegex(RuntimeError, rf"Read {log}\.log")):
                    baseline.batch(args, manifest, {"before": tool}, {}, work, samples, io.StringIO(), checks)
                encoded = json.loads(samples.getvalue())
                rows = [json.loads(line) for line in checks.getvalue().splitlines()]
                decoded, failed = rows[0], rows[-1]
                self.assertEqual(encoded["status"], "timed")
                self.assertEqual(decoded["encode_run_id"], encoded["run_id"])
                self.assertEqual(decoded["ivf_sha256"], encoded["ivf_sha256"])
                self.assertEqual(decoded["argv"][:3], ["./splot-before", "decode", "run.ivf"])
                self.assertNotEqual(decoded["run_id"], encoded["run_id"])
                if failure == "validate":
                    self.assertEqual(encoded["snapshots"], snapshots)
                    self.assertEqual(encoded["decode_ns"], decoded["process_ns"])
                    self.assertEqual(encoded["decode_argv"], decoded["argv"])
                    self.assertEqual(encoded["decode_activity"], decoded["activity"])
                    self.assertEqual(decoded["status"], "passed")
                else:
                    self.assertEqual(decoded["status"], "failed")
                    self.assertNotIn("decode_ns", encoded)
                self.check_failed_process(failed, 2)

    def test_measure_samples_activity_and_excludes_the_child(self):
        tools = ("123 95.0 splot-before\n124 90.0 /bin/rustc\n125 2.0 /bin/splot\n126 10.0 splot-probe\n"
                 "127 15.0 splot-after\n128 20.0 probe\n129 30.0 before\n130 50.0 after\n"
                 "131 30.0 SvtAv1EncApp\n132 57.0 /bin/svtav2")
        with patch.object(baseline, "command", return_value=tools):
            self.assertEqual(baseline.competing_jobs(123), 5)
            self.assertEqual(baseline.competing_jobs(), 6)

        ready = self.path.with_name("sampled")

        def signal(pid):
            ready.touch()
            return 1

        wait = ("import os, sys, time\n"
                "end = time.monotonic() + 10\n"
                "while not os.path.exists(sys.argv[1]):\n"
                "    if time.monotonic() > end: sys.exit(1)\n"
                "    time.sleep(0.01)")
        with patch.object(baseline, "competing_jobs", side_effect=signal):
            cost = {"argv": [sys.executable, "-c", wait, ready]}
            baseline.measure(cost, {}, self.path, monitor=True)
        self.assertEqual(cost["activity"][0]["concurrent"], 1)
        self.assertLess(cost["activity"][0]["offset_ns"], cost["process_ns"])

    def test_reconstruction_failure_reports_preset_and_phase(self):
        clip = {"format": "420jpeg", "size": [2, 2], "class": "camera"}
        identity = dict(run_id="call-p6", input="call", frames=1, threads=1, preset=6, ivf_sha256="hash")
        for stage, error in (("hash-encode", KeyboardInterrupt), ("hash-verify", RuntimeError),
                             ("hash-verify", ValueError)):
            with self.subTest(stage=stage, error=error):
                checks = io.StringIO()
                (self.path.parent / "avm.yuv").write_bytes(bytes(6))
                (self.path.parent / "recon.y4m").write_bytes(b"YUV4MPEG2 W2 H2\nFRAME\n" + bytes(6))
                (self.path.parent / "scores.json").write_text('{"version":"3.2.0","frames":[{"frameNum":0,"metrics":{"vmaf":82}}]}')
                (self.path.parent / "run.ivf").touch()
                (self.path.parent / "checked.yuv").write_bytes(b"different")

                def measure(record, host, log, *args, **kwargs):
                    flag = "--frame-hash" if stage == "hash-encode" else "--verify=fatal"
                    if error != ValueError and flag in record["argv"]:
                        raise error

                with patch.object(baseline, "measure", side_effect=measure), self.assertRaises(error):
                    baseline.verify(clip, identity, [], {}, self.path.parent, checks)
                rows = [json.loads(line) for line in checks.getvalue().splitlines()]
                self.assertEqual(len(rows), 5 if stage == "hash-encode" else 6)
                self.assertEqual(len({r["run_id"] for r in rows}), len(rows))
                self.assertTrue(all(r["status"] == "passed" for r in rows[:-1]))
                quality = next(row["quality"] for row in rows if row["phase"] == "quality")
                self.assertEqual(quality["vmaf"], 82)
                self.assertIn("psnr_y", quality["excluded"])
                last = rows[-1]
                self.assertEqual((last["preset"], last["phase"], last["status"], last["failure"]),
                                 (6, stage, "failed", error.__name__))
                self.assertNotIn(str(self.path.parent), checks.getvalue())

    def test_payload_excludes_headers_and_rejects_truncation_or_an_extra_packet(self):
        data = b"DKIF\x00\x00\x20\x00AV02" + bytes(20) + struct.pack("<IQ", 3, 0) + b"abc"
        self.path.write_bytes(data)
        self.assertEqual(baseline.ivf(self.path, 1), (24, hashlib.sha256(b"abc").hexdigest()))
        for bad in (data[:-1], data + struct.pack("<IQ", 1, 1) + b"x", b""):
            self.path.write_bytes(bad)
            with self.assertRaises(ValueError):
                baseline.ivf(self.path, 1)

    def test_pool_the_error_and_keep_missing_and_saturated_scores_out(self):
        metrics = [dict(mse_y=1, mse_cb=0, mse_cr=2, vmaf=100, float_ms_ssim=0.25),
                   dict(mse_y=7, mse_cb=0, mse_cr=2, vmaf=100, float_ms_ssim=0.75)]
        for fmt, peak in [("420jpeg", 255), ("420p10", 1023)]:
            scores = baseline.scores({"format": fmt, "class": "camera"}, metrics)
            self.assertAlmostEqual(scores["psnr_y"], 20 * math.log10(peak / 2))
            self.assertEqual(scores["float_ms_ssim"], 0.5)
            self.assertEqual(set(scores["excluded"]), {"psnr_cb", "vmaf"})
        del metrics[1]["vmaf"], metrics[0]["mse_cr"]
        mixed = baseline.scores({"format": "420jpeg", "class": "mixed"}, metrics)
        self.assertTrue(mixed["vmaf_diagnostic_only"])
        self.assertIn("vmaf", mixed["excluded"])
        self.assertIn("psnr_cr", mixed["excluded"])

    def test_hidden_frame_retry_tip_and_show_existing(self):
        run = dict(event="run", mode="Observe", wall_ns=200, peak_queue=3, frames=3)
        first = dict(event="source", generation=0, display=0, submit_ns=10, packet_ns=80, show_slot=-1)
        second = dict(first, display=1, submit_ns=30, packet_ns=120)
        third = dict(first, display=2, submit_ns=52, packet_ns=144, show_slot=0)
        tree = dict(event="attempt", generation=0, display=0, coding=0, retry=0, qindex=90,
                    recoded=True, tip=False, type="Key", layer=0, shown=True, implicit=False,
                    slots=0, refresh=255, wave=0, jobs=1, overlap=False, horizon=2, window=2,
                    tpl=0, filtered=False, Written=[1], Committed=[0], Replaced=[1])
        final = dict(tree, retry=1, qindex=100, recoded=False, Committed=[1], Replaced=[0])
        hidden = dict(final, display=2, coding=1, retry=0, shown=False, type="Inter")
        tip = dict(tree, display=1, coding=2, recoded=False, tip=True, type="Inter")
        rows = [run, first, second, third, tree, final, hidden, tip]

        def read(records):
            self.path.write_text("".join(json.dumps(r) + "\n" for r in records))
            return baseline.events(self.path, 3)[0]

        timing = read(rows)
        self.assertEqual((timing["first_packet_ns"], timing["p50_ns"], timing["p99_ns"]), (80, 90, 92))
        self.assertEqual(timing["retries"], 1)
        timed = read([*rows[:-1], dict(tip, motion_setup_ns=500)])
        self.assertEqual(timing["work_sha256"], timed["work_sha256"])
        changed = read([*rows[:-1], dict(tip, MotionSearch=1)])
        self.assertEqual(timing["plan_sha256"], changed["plan_sha256"])
        self.assertNotEqual(timing["work_sha256"], changed["work_sha256"])
        for index, change in [(1, dict(submit_ns=81)), (2, dict(packet_ns=70)), (3, dict(submit_ns=29)),
                              (2, dict(show_slot=1)), (3, dict(show_slot=-1)), (4, dict(Committed=[1])),
                              (5, dict(display=1)), (5, dict(retry=2)), (6, dict(coding=0)),
                              (6, dict(generation=1)), (7, dict(Replaced=[0])), (7, dict(shown=False))]:
            invalid = rows.copy()
            invalid[index] = dict(rows[index], **change)
            with self.subTest(index=index, change=change), self.assertRaises(ValueError):
                read(invalid)
        with self.assertRaises(ValueError):
            read(rows[:-2])

    def test_profile_keeps_the_reported_peak_separate_from_stack_totals(self):
        profile = ["High water mark of allocated heap + VM memory: 32 kB",
                   "Total heap + VM memory operations:  2,020  allocations: 1,012  deallocations: 1,008",
                   "1 call for 16384 bytes: first", "3 calls for 16384 bytes: second"]
        result = baseline.profile_counts(profile)
        self.assertEqual((result["peak_live_bytes"], result["allocations"]), (32768, 1012))
        self.assertEqual(result["grouped_live_bytes"], 32768)
        self.assertEqual(result["peak_live_resolution_bytes"], 1024)
        sample = ["High water mark of allocated heap + VM memory: 282,5 MB  at malloc stack log record index 3.949.636",
                  "Total heap + VM memory operations: 5.929.600  allocations: 2.964.884  deallocations: 2.964.716",
                  "14703 calls for 296358901 bytes: grouped"]
        result = baseline.profile_counts(sample)
        self.assertEqual((result["peak_live_bytes"], result["peak_live_resolution_bytes"]), (296222720, 104858))
        self.assertEqual((result["grouped_live_bytes"], result["allocations"]), (296358901, 2964884))
        self.assertEqual(result["peak_live_display"], "282,5 MB")
        sample[0] = "High water mark of allocated heap + VM memory: 1.78 GB"
        self.assertEqual(baseline.profile_counts(sample)["peak_live_bytes"], 1911260447)
        for incomplete in (profile[1:], profile[:2], profile[:1] + profile[2:],
                           ["High water mark of allocated heap + VM memory: unknown", *profile[1:]],
                           ["High water mark of allocated heap + VM memory: 0 MB", *profile[1:]]):
            with self.assertRaises(ValueError):
                baseline.profile_counts(incomplete)


class Protocol(unittest.TestCase):
    def test_select_one_cpu_per_performance_core_and_four_efficient_cores(self):
        with tempfile.TemporaryDirectory() as temp, patch.object(baseline.linux, "CPU_ROOT", Path(temp)):
            for cpu in range(12):
                topology = Path(temp) / f"cpu{cpu}" / "topology"
                topology.mkdir(parents=True)
                first = 2 * (cpu // 2)
                (topology / "core_id").write_text(str(first // 2))
                (topology / "physical_package_id").write_text("0")
                (topology / "thread_siblings_list").write_text(f"{first},{first + 1}")
            cpus = dict(p=list(range(1, 12)), e=list(range(12, 20)))
            host = dict(allowed_cpus=list(range(1, 20)), topology=cpus, eligible_cpus=cpus)
            self.assertEqual(baseline.topology(host, 1), [1])
            self.assertEqual(baseline.topology(host, 10), [1, 2, 4, 6, 8, 10, 12, 13, 14, 15])
            host["eligible_cpus"] = dict(p=[3], e=[])
            self.assertEqual(baseline.topology(host, 1), [3])
            with self.assertRaises(ValueError):
                baseline.topology(host, 10)

    def test_rounds_reverse_all_policies_and_use_identical_anchors(self):
        for case in ("observer", "baseline"):
            scheduled = list(baseline.schedule(case))
            rounds = [[spec for pair, spec in scheduled if pair == p] for p in range(5)]
            self.assertEqual(rounds[1][:-1], rounds[0])
            self.assertEqual(rounds[1][0][1:], rounds[1][-1][1:])
            self.assertEqual(rounds[1][0][1:], ("before", 6))
            for p in (1, 2, 3):
                self.assertEqual(rounds[p], rounds[p + 1][::-1])

    def test_thermal_power_and_background_activity_can_block_a_fast_run(self):
        mac = dict(concurrent=0, thermal="Note: No thermal warning level has been recorded",
                   power_mode=2, power_source="AC Power")
        self.assertEqual(baseline.conditions([mac]), [])
        busy = dict(mac, thermal="CPU_Speed_Limit = 50", power_source="Battery Power", concurrent=1)
        self.assertEqual(set(baseline.conditions([mac, busy])), {"power", "thermal", "concurrent"})
        linux = dict(concurrent=0, external_power_online=[1], thermal_throttle={"package_throttle_count": 0},
                     frequency={"scaling_governor": "performance"})
        self.assertEqual(baseline.conditions([linux]), [])
        hot = dict(linux, thermal_throttle={"package_throttle_count": 1})
        self.assertEqual(baseline.conditions([linux, hot]), ["thermal"])

    def test_control_noise_and_drift_do_not_rely_on_the_candidate(self):
        def summary(anchors, activity=None):
            snapshots = [dict(concurrent=0, thermal="Note: No thermal warning level has been recorded",
                              power_mode=2, power_source="AC Power")] * 2
            records = []
            for p, (left, right) in enumerate(anchors, 1):
                for key, t in [("a", left), ("b", right), ("legacy", 100), ("observe", 102)]:
                    records.append(dict(variant=key, pair=p, status="timed", process_ns=t,
                                        wall_ns=t, snapshots=snapshots))
            if activity:
                records[3][activity] = [dict(offset_ns=42, concurrent=1)]
            return baseline.comparison(records)

        equal = summary([(100, 100)] * 4)
        self.assertEqual(equal["flags"], [])
        for field in ("activity", "decode_activity"):
            self.assertEqual(summary([(100, 100)] * 4, field)["flags"], ["concurrent"])
        self.assertAlmostEqual(equal["observer_wall_delta_pct"]["median"], 2)
        self.assertEqual(summary([(100, 102)] * 4)["flags"], [])
        self.assertEqual(summary([(100, 110)] * 4)["flags"], ["A/A"])
        self.assertEqual(summary([(100, 100)] * 2 + [(105, 105)] * 2)["flags"], ["drift"])
        with self.assertRaises(ValueError):
            summary([(100, 100)] * 3)
