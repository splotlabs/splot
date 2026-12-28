# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Metadata fixtures only. Deliberately forbid spawning any external command."""

import io
import itertools
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import bracket as b


def fixture(job, name):
    k = job["target_kbps"]
    q = 30 + b.STRESS.index(k)
    return {
        **job,
        **b.TOOLS,
        "keys": [0],
        "point": name,
        "actual_kbps": k,
        "abs_error_pct": 0.0,
        "error_pct": 0.0,
        "xpsnr_y": q,
        "xpsnr_611": q - 1,
        "psnr_y": q + 1,
        "worst_s_y": q - 2,
        "wall_s": 1.0,
        "cpu_s": 1.0,
        "peak_kib": 100,
        "timing": "direct-single",
    }


def svt():
    template = """SVT-AV2 Encoder Lib v0.1
Pass 1/2 Encoding
SVT-AV2 Encoder Lib v0.1
Svt[info]: Level of Parallelism: 1
Number of PPCS 42
[asm level selected : up to avx512icl]
Svt[warn]: Force the look_ahead_distance to be 42
"""
    fields = {
        "width / height / fps numerator / fps denominator": "192 / 128 / 30 / 1",
        "bit-depth / color format": "8 / YUV420",
        "preset / tune / pred struct": "5 / PSNR / random access",
        "gop size / mini-gop size / key-frame type": "120 / 16 / key frame",
        "BRC mode / target bitrate (kbps)": "VBR / 96",
        "AQ mode / Variance Boost": "2 / 0",
    }
    template += "".join(f"Svt[info]: SVT [config]: {k} \t: {v}\n" for k, v in fields.items())
    return template + "Pass 2/2 Encoding\n96 30.00 fps 101 0.25 kbps\n"


class Bracket(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch("subprocess.Popen", side_effect=AssertionError("external command")))
        self.enterContext(redirect_stdout(io.StringIO()))
        self.tmp = Path(self.enterContext(TemporaryDirectory()))
        self.plan, manifest = b.matrix(self.options())
        self.jobs = manifest["points"]

    def options(self, *args):
        return b.options([str(self.tmp), "--inputs", str(self.tmp / "no-input"), *args])

    def test_smoke_is_portable_pinned_and_nonexecuting(self):
        args = self.options()
        folder, plan, manifest = b.prepare(args)
        self.assertEqual(len(plan["pairs"]), 18)
        self.assertEqual(len(self.jobs), 9)
        self.assertEqual(plan["manifest_sha256"], b.digest(folder / "campaign.json"))
        self.assertEqual(manifest["points"], self.jobs)
        self.assertEqual(b.prepare(args), (folder, plan, manifest))
        self.assertEqual({j["target_kbps"] for j in self.jobs.values()}, {96})
        commands = b.native.load(folder / "commands.json")
        for key, job in self.jobs.items():
            direct = commands[key]["direct"]
            self.assertEqual(direct[:3], ["taskset", "-c", "1"])
            if job["engine"] == "svt":
                for flag, value in (
                    ("--passes", "2"),
                    ("--keyint", "120"),
                    ("--lp", "1"),
                    ("--pred-struct", "2"),
                    ("--irefresh-type", "2"),
                    ("--stats", "pass.log"),
                    ("--color-range", "0"),
                    ("--rc", "1"),
                    ("--tune", "1"),
                ):
                    self.assertEqual(direct[direct.index(flag) + 1], value)
            else:
                self.assertIn("--two-pass", direct)
                self.assertIn("off", direct)
                self.assertIn("on", commands[key]["quality"])
        with self.assertRaisesRegex(ValueError, "changed"):
            b.prepare(self.options("--cpu", "0"))

    def test_matrices_and_signed_settings(self):
        for title, tier in itertools.product(b.INPUTS, ("grid", "dense")):
            plan, m = b.matrix(
                self.options(
                    "--tier",
                    tier,
                    "--pair",
                    "5:5",
                    "--pair",
                    "5:6",
                    "--title",
                    title,
                    "--passes",
                    "both",
                )
            )
            rates = b.CAMERA if title == "BlueSky" else b.STRESS
            expected = sorted(rates + (b.extra_points(rates) if tier == "dense" else []))
            self.assertEqual(sorted({j["target_kbps"] for j in m["points"].values()}), expected)
            self.assertEqual(len(m["points"]), 6 * len(expected))
            self.assertEqual(len(plan["pairs"]), 4 * len(expected))
            self.assertTrue(all(j["split"] == "dev" for j in m["points"].values()))
            self.assertTrue(
                all(j["depth"] == (10 if title == "zoom10" else 8) for j in m["points"].values())
            )
        for pairs in ([], ["6:8"], ["4:11"], ["5:5", "5:5"], ["5:5", "4:6", "3:7", "3:8"]):
            with self.assertRaises(ValueError):
                b.matrix(self.options("--tier", "grid", *["--pair=" + s for s in pairs]))

    def test_native_validation(self):
        hashes = {
            **{
                j["binary"]: self.plan["builds"][j["binary"]]["binary_sha256"]
                for j in self.jobs.values()
            },
            "frame-score": b.TOOLS["frame_score_sha256"],
            "avmdec": b.TOOLS["avmdec_sha256"],
        }
        self.enterContext(patch.object(b.native, "digest", side_effect=hashes.__getitem__))
        self.enterContext(patch.object(b.campaign, "tool", side_effect=lambda name: name))
        self.enterContext(patch.object(b.native, "verify_build"))
        manifest = {"tools": b.pilot.TOOLS, "points": self.jobs}
        info = {"os": "Linux", "allowed": [1]}
        self.assertEqual(b.native.validate_manifest(self.plan, manifest, info), b.TOOLS)
        with self.assertRaisesRegex(ValueError, "placement"):
            b.native.validate_manifest(self.plan, manifest, dict(info, allowed=[0]))
        with (
            patch.object(b.campaign, "tool", side_effect=ValueError("unavailable executable")),
            self.assertRaisesRegex(ValueError, "unavailable"),
        ):
            b.native.validate_manifest(self.plan, manifest, info)

    def test_runtime_evidence(self):
        job = self.jobs[self.plan["pairs"][0][0]]
        self.assertEqual(b.match.effective(job, svt(), 808)["forced_lookahead"], 42)
        for key in (
            "PSNR",
            "random access",
            "120 / 16",
            "8 / YUV420",
            "VBR / 96",
            "101",
            "Parallelism: 1",
        ):
            with self.assertRaises(ValueError):
                b.match.effective(job, svt().replace(key, "mismatch"), 808)
        with self.assertRaisesRegex(ValueError, "fallback"):
            b.campaign.check_passes("svt", 2, [svt() + "enforcing one-pass"], 55)
        with self.assertRaisesRegex(ValueError, "pass logs"):
            b.campaign.check_passes("svt", 2, [svt().replace("Pass 2/2", "")], 55)
        with self.assertRaisesRegex(ValueError, "statistics"):
            b.campaign.check_passes("svt", 2, [svt()], 0)

    def test_receipt_replay_and_stale_stats(self):
        job = self.jobs[self.plan["pairs"][0][0]]
        (self.tmp / "encode1.stderr").write_text(svt())
        stats = self.tmp / "pass.log"
        stats.write_text("test")
        costs = {"cpu_s": 1, "wall_s": 2, "peak_kib": 3}
        row = {"payload_bits": 808, "exe_sha256": "a", "ivf_sha256": "b"}
        receipt = {
            **row,
            **costs,
            "processes": [costs],
            "stats_sha256": b.digest(stats),
            "analysis_bytes": 4,
        }
        b.campaign.write_json(self.tmp / "scored.json", receipt)
        b.costs(self.tmp, job, row, False, {})
        self.assertEqual(row["timing"], "audited-single")
        stats.write_text("edit")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            b.costs(self.tmp, job, row, False, {})
        stats.write_text("test")
        b.campaign.write_json(self.tmp / "scored.json", dict(receipt, cpu_s=2))
        with self.assertRaisesRegex(ValueError, "cost"):
            b.costs(self.tmp, job, row, False, {})

    def test_direct_trial_receipt_reuses_identical_audited_stream(self):
        name = self.plan["pairs"][0][1]
        job = self.jobs[name]
        score = {
            "point": name,
            "payload_bits": 808,
            "exe_sha256": "a",
            "ivf_sha256": "b",
            "diagnostic_gaps": [],
        }
        proc = {"cpu_s": 1, "wall_s": 2, "peak_kib": 3}
        receipt = {**score, **proc, "processes": [proc], "stats_sha256": None, "analysis_bytes": 0}
        summary = "192x128 yuv420 8-bit 30.00 fps, vbr 96 kbit/s, preset 10, 1 threads"
        progress = "pass 1/2 frame 96/96 done\npass 2/2 frame 96/96 done"
        (self.tmp / "encode1.stderr").write_text(summary + "\n" + progress)
        b.campaign.write_json(self.tmp / "scored.json", receipt)
        b.costs(self.tmp, job, score, False, {})
        self.assertEqual(score["effective"]["bitrate_mini_gop_natural"], 1)
        self.enterContext(patch.object(b.campaign, "tool", side_effect=lambda name: name))
        cmd = b.campaign.commands("splot-stock", dict(job, audit=False), job["source"], job)[0]
        direct = dict(proc, exit=0, argv=["taskset", "-c", "1"] + cmd)
        receipt.update(processes=[direct], before={}, after={})
        (self.tmp / "encode1.stderr").write_text("")
        b.campaign.write_json(self.tmp / "encode1.json", direct)
        path = self.tmp / "trial.json"
        b.campaign.write_json(path, receipt)
        b.costs(self.tmp, job, score, True, {"os": "Linux"})
        self.assertEqual(score["timing"], "direct-single")
        b.campaign.write_json(path, dict(receipt, ivf_sha256="changed"))
        with self.assertRaisesRegex(ValueError, "different output"):
            b.costs(self.tmp, job, score, True, {"os": "Linux"})
        direct["argv"][2] = "0"
        b.campaign.write_json(path, receipt)
        with self.assertRaisesRegex(ValueError, "command"):
            b.costs(self.tmp, job, score, True, {"os": "Linux"})

    def test_fixture_end_to_end_and_resume(self):
        args = self.options("--mode", "run")
        dest, plan, manifest = b.prepare(args)
        machine = {"os": "Linux", "allowed": [1]}

        def folder(*, path):
            path.mkdir()

        def score(path, job, *unused):
            return fixture(job, path.name)

        self.enterContext(patch.object(b.host, "inventory", return_value=machine))
        self.enterContext(patch.object(b.native, "validate_manifest"))
        self.enterContext(patch.object(b, "verify_input"))
        self.enterContext(patch.object(b.campaign, "y4m", return_value={"width": 192}))
        self.enterContext(patch.object(b.native, "verify_score", side_effect=score))
        self.enterContext(patch.object(b, "costs"))
        point = self.enterContext(
            patch.object(
                b.campaign, "point", side_effect=lambda job, path, tools: folder(path=path)
            )
        )
        trial = self.enterContext(
            patch.object(b.native, "trial", side_effect=lambda path, job, row: folder(path=path))
        )
        b.execute(args, dest, plan, manifest)
        self.assertEqual((point.call_count, trial.call_count), (9, 9))
        expected = b.native.load(dest / "screen.json")
        self.assertEqual(len(expected["comparisons"]), 18)
        self.assertEqual(expected["preset_pairs_by_cost_gap"]["2"][0], "3:10")
        b.execute(args, dest, plan, manifest)
        args.mode = "report"
        b.execute(args, dest, plan, manifest)
        self.assertEqual(expected, b.native.load(dest / "screen.json"))
        self.assertEqual((point.call_count, trial.call_count), (9, 9))
        machine["allowed"] = [0, 1]
        with self.assertRaisesRegex(ValueError, "different host"):
            b.execute(args, dest, plan, manifest)

    def test_costs_and_key_mismatch(self):
        a, b_name = self.plan["pairs"][0]
        left = fixture(self.jobs[a], a)
        right = fixture(self.jobs[b_name], b_name)
        for change in (
            {"keyint": 240},
            {"keys": [0, 64]},
            {"saturated": True},
            {"cpu_s": 0},
            {"passes": 1},
            {"depth": 10},
            {"timing": "audited-single"},
        ):
            with self.assertRaises(ValueError):
                b.match.compare(left, {**right, **change})
        self.assertFalse(b.match.compare(left, right)["matched_time"])
        self.assertTrue(b.match.compare(left, dict(right, cpu_s=1.05))["inside_single_sample_5pct"])
        self.assertFalse(
            b.match.compare(left, dict(right, wall_s=1.051))["inside_single_sample_5pct"]
        )

    def test_speed_neighbors_without_extrapolation(self):
        result = b.match.neighbors(
            {"a": [("lower", 0.9), ("near", 0.99), ("upper", 1.3)], "b": [("fast", 0.2)]}
        )
        self.assertEqual(
            result["a"], {"at_or_below": "near", "at_or_above": "upper", "bracketed": True}
        )
        self.assertIsNone(result["b"]["at_or_above"])
        self.assertFalse(result["b"]["bracketed"])

    def test_missing_points_block_curves(self):
        rows = {k: fixture(j, k) for k, j in self.jobs.items()}
        first = next(iter(rows))
        del rows[first]
        with self.assertRaisesRegex(ValueError, "ledger"):
            b.match.report(self.plan, self.jobs, rows, {})
        result = b.match.report(self.plan, self.jobs, rows, {first: "missing"})
        self.assertTrue(all("blocked" in v for v in result["curves"].values()))
        self.assertEqual(sum("blocked" in pair for pair in result["comparisons"]), 6)
        self.assertEqual(len(result["preset_pairs_by_cost_gap"]["2"]), 12)
        self.assertFalse(result["matched_time"])

    def test_diagnostic_curves_and_invalid_domains(self):
        plan, m = b.matrix(self.options("--tier", "grid", "--pair", "5:8"))
        jobs = m["points"]
        rows = {k: fixture(j, k) for k, j in jobs.items()}

        def curve():
            v = b.match.report(plan, jobs, rows, {})
            self.assertFalse(v["matched_time"])
            return next(iter(v["curves"].values()))["observed_curve_only"]

        self.assertAlmostEqual(curve()["metrics"]["xpsnr_y"]["pchip"], 0)
        self.assertEqual(curve()["midpoints"], [68, 136, 272])
        rows[plan["pairs"][1][1]]["actual_kbps"] = 48
        self.assertIn("nonmonotone", curve()["metrics"]["xpsnr_y"]["invalid"])
        rows[plan["pairs"][1][1]]["actual_kbps"] = 96
        for _, k in plan["pairs"]:
            rows[k]["xpsnr_y"] += 10
        self.assertIn("no common", curve()["metrics"]["xpsnr_y"]["invalid"])


if __name__ == "__main__":
    unittest.main()
