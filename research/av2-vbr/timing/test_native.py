# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Synthetic receipts and framing only. No codec is run by these tests."""

import json
import struct
import subprocess
import sys
import tempfile
import unittest
from fractions import Fraction
from pathlib import Path
from unittest.mock import patch

import audit
import fronts
import host
import native
import setup_plan
from native import campaign, digest, rate_metrics


class TimingFixture(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.video = self.root / "source.y4m"
        self.video.write_bytes(b"YUV4MPEG2 W2 H2 C420 F30:1 Ip\n" + (b"FRAME\n" + bytes(6)) * 3)
        self.ivf = struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"AV02", 2, 2, 30, 1, 0, 0)
        self.ivf += b"".join(struct.pack("<IQB", 1, n, 0) for n in range(3))
        self.exe = digest(sys.executable)
        self.tools = {k + "_sha256": self.exe for k in ("scorer", "avmdec", "frame_score")}
        self.info = {"os": "Linux", "logical": 4, "allowed": [0, 1, 2, 3]}
        self.plan = {
            "mode": "development",
            "host": "development",
            "budget": "1T",
            "cpus": [0],
            "pairs": [["a", "b"]],
            "tool_hashes": self.tools,
            "builds": {
                sys.executable: {
                    "revision": "1" * 40,
                    "binary_sha256": self.exe,
                    "toolchain": "example",
                    "target_flags": "example",
                    "build_command": "example",
                }
            },
        }
        self.jobs, self.scores = {}, {}
        for point, preset in (("a", 6), ("b", 7)):
            folder = self.root / point
            folder.mkdir()
            (folder / "encode1.stderr").write_text("pass 1/2\npass 2/2\n")
            stream = folder / "out.ivf"
            stream.write_bytes(self.ivf)
            self.jobs[point] = {
                "setting": point,
                "class": "example",
                "source": str(self.video),
                "binary": sys.executable,
                "engine": "splot",
                "threads": 1,
                "cpus": [0],
                "preset": preset,
                "keyint": 120,
                "passes": 2,
                "target_kbps": 100,
                "input_sha256": digest(self.video),
                "audit": True,
                "title_id": "synthetic",
                "split": "dev",
            }
            data = dict(campaign.y4m(self.video), **self.jobs[point], **self.tools)
            campaign.write_json(folder / "requested.json", self.jobs[point])
            data.update(rate_metrics([8] * 3, Fraction(30), 100))
            (cmd,) = campaign.commands(
                campaign.tool(sys.executable), data, self.video.resolve(), data
            )
            process = {
                "argv": ["taskset", "-c", "0"] + cmd,
                "wall_s": 1,
                "cpu_s": 1,
                "peak_kib": 1,
                "exit": 0,
            }
            campaign.write_json(folder / "encode1.json", process)
            for step in ("reference", "decode", "scores", "validate", "inspect"):
                campaign.write_json(folder / f"{step}.json", {"exit": 0, "wall_s": 1, "cpu_s": 1})
            campaign.write_json(folder / "packets.json", {"bits": [8] * 3, "pts": [0, 1, 2]})
            (folder / "reference.csv").write_text("bytes,qp\n" + "1,50\n" * 3)
            (folder / "scores.stdout").write_text(
                "kind,index,xpsnr_y,xpsnr_u,xpsnr_v,psnr_y\n"
                "frame,0,30,28,28,33\nframe,1,32,28,28,33\nframe,2,28,28,28,33\n"
                "video,3,32,28,28,33\n"
            )
            data.update(
                xpsnr_y=32,
                xpsnr_611=31,
                psnr_y=33,
                worst_s_y=30,
                last_s_y=30,
                worst_at=0,
                p95_jump_y=4,
                std_y=(8 / 3) ** 0.5,
                decode_wall_s=1,
                decode_cpu_s=1,
                keys=[0],
                immediate=3,
                implicit=0,
                processes=[process],
                analysis_bytes=0,
                exe_sha256=self.exe,
                ivf_sha256=digest(stream),
                raw_sha256=digest(self.video),
            )
            campaign.write_json(folder / "scored.json", data)
            self.scores[point] = dict(data, point=point, diagnostic={}, diagnostic_gaps=[])
        self.manifest = {
            "points": self.jobs,
            "tools": {k: sys.executable for k in ("splot", "avmdec", "frame_score")},
        }


class TimingTests(TimingFixture):
    def test_external_launch_without_pythonpath(self):
        for script in ("audit", "instrument", "latency", "native", "sanity", "score", "setup_plan"):
            path = Path(__file__).resolve().with_name(f"{script}.py")
            check = subprocess.run(
                [sys.executable, "-E", "-B", "-S", path, "--help"],
                cwd=self.root,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(check.returncode, 0, f"{script} failed: {check.stderr}")

    def prepare(self):
        with patch.object(native, "verify_build"):
            return native.prepare(self.plan, self.manifest, self.root, self.info)

    def fake(self, folder, source, params, score):
        self.assertFalse(params["audit"])
        (folder / "out.ivf").write_bytes(self.ivf)
        process = {"wall_s": 1, "cpu_s": 1, "peak_kib": 10, "user_s": 0.8, "sys_s": 0.2, "exit": 0}
        (cmd,) = campaign.commands(campaign.tool(params["binary"]), params, source, score)
        process["argv"] = ["taskset", "-c", "0"] + cmd
        campaign.write_json(folder / "encode1.json", process)
        return dict(process, processes=[process], exe_sha256=self.exe)

    def run_pair(self, encode, conditions=None):
        with (
            patch.object(campaign, "encode", side_effect=encode),
            patch.object(host, "conditions", side_effect=conditions, return_value={"ac": True}),
        ):
            return native.paired(
                self.root / "trials", ["a", "b"], self.jobs, self.scores, self.info
            )

    def test_full_fixture_and_independent_replay(self):
        setup = self.root / "setup"
        out = self.root / "timing"
        recipe = dict(self.plan, **self.manifest)
        with (
            patch.object(native, "verify_build"),
            patch.object(host, "inventory", return_value=self.info),
        ):
            setup_plan.configure(recipe, "development", "1T", setup)
            plan = setup / "plan.json"
            args = [
                "native.py",
                str(plan),
                str(setup / "campaign.json"),
                str(self.root),
                str(out),
                "--plan-sha256",
                digest(plan),
            ]
            with (
                patch.object(sys, "argv", args),
                patch.object(campaign, "encode", side_effect=self.fake),
                patch.object(host, "conditions", return_value={"ac": True}),
            ):
                native.main()
        self.assertEqual(audit.audit(out), 1)
        trial = out / "0/0-aa-0-b/trial.json"
        good = native.load(trial)
        for field, value, reason in (
            ("before", {"ac": False}, "drift"),
            ("started", "2099-01-01T00:00:00+00:00", "reordered"),
        ):
            campaign.write_json(trial, dict(good, **{field: value}))
            with self.assertRaisesRegex(ValueError, reason):
                audit.audit(out)
        campaign.write_json(trial, good)
        process = out / "0/0-ab-1-a/encode1.json"
        campaign.write_json(process, dict(native.load(process), cpu_s=99))
        with self.assertRaisesRegex(ValueError, "process"):
            audit.audit(out)

    def test_workload_lock_and_stale_statistics(self):
        frozen = native.suite_digest(self.plan, self.jobs)
        self.jobs["a"]["cpus"] = [5]
        self.assertEqual(frozen, native.suite_digest(self.plan, self.jobs))
        self.jobs["a"]["cpus"] = [0]
        self.jobs["a"]["passes"] = 1
        self.assertNotEqual(frozen, native.suite_digest(self.plan, self.jobs))
        self.jobs["a"]["passes"] = 2
        (self.root / "a/pass.log").write_bytes(b"stale")
        with self.assertRaisesRegex(ValueError, "stale statistics"):
            self.prepare()

    def test_schedule_pairing_and_receipts(self):
        rows = self.prepare()
        self.assertIn("missing latency receipt", rows["a"]["diagnostic_gaps"])
        result = self.run_pair(self.fake)
        self.assertEqual(len(result["attempts"]), 1)
        self.assertTrue(result["matched_time"])
        self.assertEqual(result["a"]["fps_total"], 3)
        for phase in ("aa", "ab"):
            for n, side in fronts.schedule():
                folder = self.root / "trials" / f"0-{phase}-{n}-{side}"
                receipt = native.load(folder / "trial.json")
                self.assertEqual(receipt["point"], "a" if phase == "aa" else side)
                self.assertFalse((folder / "out.ivf").exists())

    def test_noisy_control_keeps_all_attempts(self):
        def noisy(folder, *args):
            trial = self.fake(folder, *args)
            trial["cpu_s"] = 1.04 if folder.name.endswith("-b") else 1
            return trial

        result = self.run_pair(noisy)
        self.assertEqual(len(result["attempts"]), 3)
        self.assertIn("blocked", result)
        self.assertEqual(len(list((self.root / "trials").glob("*/trial.json"))), 30)
        self.assertFalse(any((self.root / "trials").glob("*-ab-*")))

    def test_throttle_retries_and_warmup_exclusion(self):
        def warm(folder, *args):
            trial = self.fake(folder, *args)
            if "-0-" in folder.name:
                trial["wall_s"] = 1e4
            return trial

        result = self.run_pair(
            warm, iter([{"ac": True}, {"ac": True, "throttle": True}] + [{"ac": True}] * 40)
        )
        self.assertEqual(len(result["attempts"]), 2)
        self.assertTrue(result["attempts"][0]["faults"])
        self.assertEqual(result["b"]["wall_s"], 1)

    def test_early_failure_with_no_success_receipt(self):
        with self.assertRaisesRegex(ValueError, "failed"):
            self.run_pair(ValueError("failed before pass two"))
        trial = self.root / "trials" / "0-aa-0-a" / "trial.json"
        self.assertIn("failed", native.load(trial)["error"])
        self.assertFalse(any((self.root / "trials").glob("*-ab-*")))

    def test_stale_score_stream_and_changed_timed_stream(self):
        (self.root / "a/out.ivf").write_bytes(self.ivf + b"bad")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.prepare()

        def bad(folder, *args):
            receipt = self.fake(folder, *args)
            (folder / "out.ivf").write_bytes(b"stale")
            return receipt

        with self.assertRaisesRegex(ValueError, "differs"):
            self.run_pair(bad)

    def test_wrong_score_payload_and_different_key_spacing(self):
        path = self.root / "b/scored.json"
        data = native.load(path)
        campaign.write_json(path, dict(data, payload_bits=25))
        with self.assertRaisesRegex(ValueError, "payload_bits"):
            self.prepare()
        campaign.write_json(path, dict(data, keys=[0, 2]))
        with self.assertRaisesRegex(ValueError, "keys mismatch"):
            self.prepare()

    def test_independent_temporal_and_payload_evidence(self):
        score = self.root / "a/scored.json"
        data = native.load(score)
        for field in ("last_s_y", "p95_jump_y", "std_y", "xpsnr_611"):
            campaign.write_json(score, dict(data, **{field: 99}))
            with self.assertRaisesRegex(ValueError, field):
                self.prepare()
        campaign.write_json(score, data)
        (self.root / "a/reference.csv").write_text("bytes,qp\n1,50\n")
        with self.assertRaisesRegex(ValueError, "AVM packet"):
            self.prepare()

    def test_external_two_process_evidence(self):
        root = self.root / "b"
        stats = root / "pass.log"
        stats.write_text("nyav2-pass-stats 1\ndisplay\tdecode\tbits\n0\t0\t8\n2\t1\t8\n1\t2\t8\n")
        for engine in ("avm", "nyav2"):
            params = self.jobs["b"]
            params["engine"] = engine
            data = native.load(root / "scored.json")
            commands = campaign.commands(
                campaign.tool(sys.executable), params, self.video.resolve(), data
            )
            self.assertEqual(len(commands), 2)
            template = data["processes"][0]
            data.update(
                engine=engine,
                processes=[],
                stats_sha256=digest(stats),
                analysis_bytes=stats.stat().st_size,
            )
            for i, cmd in enumerate(commands, 1):
                process = dict(template, argv=["taskset", "-c", "0"] + cmd)
                data["processes"].append(process)
                campaign.write_json(root / f"encode{i}.json", process)
                text = (
                    f"pass {i}/2"
                    if engine == "avm"
                    else "3 pictures, 3 bytes in 1.0 seconds, 1 threads, stream digest abcd,"
                )
                (root / f"encode{i}.stderr").write_text("")
                (root / f"encode{i}.stdout").write_text(text)
            campaign.write_json(root / "scored.json", data)
            self.assertEqual(self.prepare()["b"]["engine"], engine)
            (root / "encode2.stdout").write_text("")
            with self.assertRaisesRegex(ValueError, "absent"):
                self.prepare()
        (root / "encode2.stdout").write_text(text.replace("1 threads", "2 threads"))
        with self.assertRaisesRegex(ValueError, "worker budget"):
            self.prepare()

    def test_single_rate_diagnostic_allowed_outside_the_frozen_grid(self):
        pair = self.run_pair(self.fake)
        self.assertIn(
            "need four distinct target rates", fronts.reduce_pairs([pair])["curves"][0]["blockers"]
        )
        for split in ("dev", "calibration"):
            for job in self.jobs.values():
                job["split"] = split
                job["target_kbps"] = 68
            with self.subTest(split=split), patch.object(native, "verify_build"):
                self.assertEqual(
                    native.validate_manifest(self.plan, self.manifest, self.info), self.tools
                )

    def test_no_comparator_and_no_go(self):
        self.plan["pairs"] = []
        with self.assertRaisesRegex(ValueError, "no comparator"):
            self.prepare()
        self.assertTrue(fronts.reduce_pairs([{"blocked": "noisy"}])["no_comparator"])
        path = self.root / "plan.json"
        path.write_text(json.dumps({"mode": "no-go"}))
        argv = [
            "native.py",
            str(path),
            "missing",
            "missing",
            "missing",
            "--plan-sha256",
            digest(path),
        ]
        with patch.object(sys, "argv", argv), self.assertRaisesRegex(SystemExit, "No-go"):
            native.main()

    def test_request_overrides_and_mismatches(self):
        for key in ("SPLOT_SIMD", "SPLOT_RND_ALLOC", "SPLOT_OBSERVE"):
            with patch.dict("os.environ", {key: "forced"}), self.assertRaises(ValueError):
                host.check_environment()
        for flags in (["--progress=on"], ["--threads", "4"], ["--rc=cbr"], ["--two-pass"]):
            with self.assertRaisesRegex(ValueError, "override"):
                native.check_job(dict(self.jobs["a"], extra=flags))
        with self.assertRaisesRegex(ValueError, "untraced"):
            native.check_job(dict(self.jobs["a"], trace=True))
        self.jobs["b"].update(extra=["--low-delay"])
        with self.assertRaisesRegex(ValueError, "prediction"):
            self.prepare()
        self.jobs["b"].update(extra=[], keyint=60)
        with self.assertRaisesRegex(ValueError, "keyint"):
            self.prepare()

    def test_invalid_times_and_order(self):
        for value in (0, -1, float("inf"), float("nan")):
            with self.assertRaisesRegex(ValueError, "invalid trial"):
                fronts.medians(samples(cpu=value))
            with self.assertRaisesRegex(ValueError, "first_packet_s"):
                fronts.diagnostic(self.scores["a"], dict(self.scores["a"], first_packet_s=value))
        with self.assertRaisesRegex(ValueError, "unbalanced"):
            fronts.medians(samples()[::-1])
        with self.assertRaisesRegex(ValueError, "ivf_sha256"):
            fronts.diagnostic(self.scores["a"], dict(self.scores["a"], ivf_sha256="changed"))

    def test_mismatch_hidden_by_average(self):
        pairs = []
        for n, cpu in enumerate((0.93, 1.07, 1, 1), 1):
            costs = fronts.medians(samples(cpu=cpu))
            points = {
                k: dict(
                    row, **costs[k], target_kbps=n, actual_kbps=n, xpsnr_y=30 + n, xpsnr_611=29 + n
                )
                for k, row in self.scores.items()
            }
            pairs.append(fronts.compare(points, costs))
        reduced = fronts.reduce_pairs(pairs)
        self.assertEqual(reduced["curves"][0]["unmatched_cost"], [1, 2])
        self.assertEqual([r["matched_time"] for r in reduced["fronts"]], [[], [], ["b"], ["b"]])
        pairs[-1]["b"]["actual_kbps"] = 3
        self.assertIn(
            "duplicate or nonmonotone actual_kbps",
            fronts.reduce_pairs(pairs)["curves"][0]["blockers"],
        )
        for pair in pairs:
            pair["b"]["xpsnr_y"] += 4
        self.assertIn(
            "insufficient common xpsnr_y", fronts.reduce_pairs(pairs)["curves"][0]["blockers"]
        )

    def test_native_coverage_and_output_hashes(self):
        runs = [
            ({"host": h, "budget": b, "mode": "frozen", "suite_sha256": "lock"}, self.scores)
            for h, b in (
                ("apple", "1T"),
                ("apple", "4T"),
                ("intel", "1T"),
                ("intel", "4T"),
                ("intel", "all"),
            )
        ]
        self.assertEqual(audit.compare_runs(runs, True), [])
        with self.assertRaisesRegex(ValueError, "incomplete"):
            audit.compare_runs(runs[:-1], True)
        changed = dict(self.scores, a=dict(self.scores["a"], ivf_sha256="changed"))
        with self.assertRaisesRegex(ValueError, "Splot output"):
            audit.compare_runs([runs[0], (runs[1][0], changed)], False)
        self.assertEqual(len(audit.compare_runs([runs[0], (runs[2][0], changed)], False)), 1)

    def test_diagnostics_and_guardrails(self):
        costs = fronts.medians(samples())
        rows = {}
        for side in "ab":
            row = self.scores[side]
            sample = dict(
                row,
                runtime_simd="AVX2",
                latency_source="encoder-events",
                first_packet_s=1,
                p99_packet_interval_s=0.1,
                drain_s=1 if side == "a" else 1.11,
                pass1_wall_s=0.2,
                pass1_cpu_s=0.2,
                pass2_wall_s=2,
                pass2_cpu_s=2,
            )
            diag, gaps = fronts.diagnostic(row, sample)
            rows[side] = dict(row, **costs[side], diagnostic=diag, diagnostic_gaps=gaps)
        rows["b"]["peak_kib"] = 1.03
        comparison = fronts.compare(rows, costs)
        self.assertEqual(comparison["guards"], ["peak_kib", "drain_s"])
        self.assertFalse(comparison["gaps"])

    def test_tail_and_burst_flags_at_achieved_rates(self):
        costs = fronts.medians(samples())
        rows = {side: dict(row, **costs[side]) for side, row in self.scores.items()}
        rows["b"].update(last_s_y=29.4, p95_jump_y=4.51, peak_bits=16)
        expected = ["last_s_y", "p95_jump_y", "peak_bits"]
        comparison = fronts.compare(rows, costs)
        self.assertEqual(comparison["guards"], expected)
        rows["b"]["actual_kbps"] *= 1.1
        comparison = fronts.compare(rows, costs)
        self.assertFalse(comparison["guards"])
        self.assertTrue(comparison["at_observed_rates"]["requires_rate_match"])
        self.assertEqual(comparison["at_observed_rates"]["temporal_or_burst_flags"], expected)

    def test_topology(self):
        cpu = dict(
            self.info,
            model="Intel(R) Core(TM) i7-12700H",
            arch="x86_64",
            features=[],
            allowed=list(range(10)),
            logical=10,
            online=list(range(10)),
            performance=list(range(8)),
            efficiency=[8, 9],
            siblings={str(i): [i // 2 * 2, i // 2 * 2 + 1] for i in range(8)},
        )
        self.assertEqual(host.placement(cpu, "intel", "4T", [0, 2, 4, 6]), 4)
        with self.assertRaisesRegex(ValueError, "quota"):
            host.placement(dict(cpu, quota="200000 100000"), "intel", "4T", [0, 2, 4, 6])
        self.assertEqual(host.placement(cpu, "intel", "all", list(range(10))), 10)
        for cores in ([7, 8, 9], [9], []):
            with self.assertRaisesRegex(ValueError, "topology"):
                host.placement(dict(cpu, efficiency=cores), "intel", "1T", [0])
        for bad in ([0, 1, 2, 4], [0, 2, 4, 8], [0, 0, 2, 4]):
            with self.assertRaises(ValueError):
                host.placement(cpu, "intel", "4T", bad)
        apple = {
            "os": "Darwin",
            "model": "Apple M2 Max",
            "arch": "arm64",
            "performance": "8",
            "efficiency": "4",
            "translated": "0",
            "logical": 12,
        }
        self.assertEqual(host.placement(apple, "apple", "1T", []), 1)
        with self.assertRaises(ValueError):
            host.placement(dict(apple, translated="1"), "apple", "1T", [])
        with self.assertRaises(ValueError):
            host.placement(dict(apple, efficiency="0"), "apple", "1T", [])
        self.assertEqual(host.numbers("0-2,5,7-8"), [0, 1, 2, 5, 7, 8])


def samples(cpu=1):
    return [
        {"pair": n, "side": s, "cpu_s": cpu if s == "b" else 1, "wall_s": 1, "peak_kib": 1}
        for n, s in fronts.schedule()
    ]
