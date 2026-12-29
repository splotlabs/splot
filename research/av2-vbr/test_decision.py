# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Entirely synthetic points. All decisions are vetoes or referrals for review."""

import math
import unittest
from argparse import Namespace
from fractions import Fraction
from unittest.mock import patch

import decision as d


def point(name, title, kind, rate, improve):
    item = {
        "input_sha256": title * 4,
        "title_id": title,
        "class": kind,
        "suite": "main",
        "split": "sealed",
        "point": name + title + str(rate),
        "engine": "splot",
        "setting": name,
        "preset": 8,
        "passes": 2,
        "source_sha": d.frozen.BASE if name == "base" else "f" * 40,
        "width": 1280,
        "height": 720,
        "depth": 8,
        "frames": 900,
        "fps": "30",
        "chroma": "420",
        "full_range": False,
        "keys": [0, 120],
        "keyint": 120,
        "threads": 1,
        "scorer_sha256": "a" * 64,
        "avmdec_sha256": "b" * 64,
        "frame_score_sha256": "c" * 64,
        "ssimulacra2_sha256": "d" * 64,
        "target_kbps": rate,
        "actual_kbps": float(rate),
        "error_pct": 0.0,
        "abs_error_pct": 0.0,
        "payload_bits": rate * 30000,
        "peak_bits": rate * 128,
        "p95_bits": rate * 64,
        "wall_s": 1.0,
        "cpu_s": 1.0,
        "peak_kib": 4096,
        "diagnostic": dict.fromkeys(d.DELAYS, 0.1),
        "diagnostic_gaps": [],
        "worst_s_y": 28.0,
        "last_s_y": 29.0,
        "p95_jump_y": 1.0,
        "retries": 0,
        "max_retries": 0,
    }
    for k in d.report.METRICS:
        item[k] = 30 + 3 * math.log2(rate / 500) + improve
    return item


def pairs(title="item", kind="camera", diff=0.1, grid=(500, 1000, 2000, 4000)):
    result = []
    for rate in grid:
        a = point("base", title, kind, rate, 0)
        b = point("trial", title, kind, rate, diff)
        result.append({"a": a, "b": b, "names": [a["point"], b["point"]], "matched_time": True})
    return result


class Decision(unittest.TestCase):
    def test_exact_direction_delivered_rate_and_duration(self):
        points = pairs()
        data = d.curve(points)
        self.assertEqual(data["vetoes"], [])
        self.assertAlmostEqual(
            data["metrics"]["xpsnr_y"]["pchip"], 100 * (2 ** (-0.1 / 3) - 1), places=8
        )
        bad = points[0]["a"]
        bad["frames"] += 1
        with self.assertRaisesRegex(ValueError, "duration"):
            d.check_rate(bad)
        bad["frames"] -= 1
        bad["fps"] = "30000/1001"
        actual = Fraction(500000, 1001)
        error = 100 * (actual / 500 - 1)
        bad.update(
            actual_kbps=float(actual), error_pct=float(error), abs_error_pct=float(abs(error))
        )
        d.check_rate(bad)
        bad["actual_kbps"] = 500
        with self.assertRaisesRegex(ValueError, "duration"):
            d.check_rate(bad)

    def test_reversed_improvement_is_a_regression(self):
        p = pairs()[0]
        self.assertTrue(d.direction(p["a"], p["b"], "f" * 40))
        self.assertFalse(d.direction(p["b"], p["a"], "f" * 40))
        reversed_pairs = [dict(p, a=p["b"], b=p["a"]) for p in pairs()]
        self.assertGreater(d.curve(reversed_pairs)["metrics"]["xpsnr_y"]["pchip"], 2)
        with self.assertRaisesRegex(ValueError, "reversed sign"):
            d.reduce_host({"candidate_sha": "f" * 40}, {}, reversed_pairs)

    def test_no_overlap_saturation_and_pairing(self):
        points = pairs(diff=20)
        result = d.curve(points)
        self.assertIn("no common", result["metrics"]["xpsnr_y"]["invalid"])
        self.assertTrue(result["vetoes"])
        points[1]["a"]["saturated"] = True
        with self.assertRaisesRegex(ValueError, "saturated"):
            d.curve(points)
        points[1]["b"]["keys"] = [0]
        with self.assertRaisesRegex(ValueError, "keys mismatch"):
            d.curve(points)

    def test_tail_cost_and_attempt_guards_each_veto(self):
        for key, value in (
            ("cpu_s", 1.051),
            ("wall_s", 1.051),
            ("peak_kib", 4200),
            ("last_s_y", 28.49),
            ("worst_s_y", 27.49),
            ("p95_jump_y", 1.51),
            ("peak_bits", 4000000),
            ("p95_bits", 400000),
            ("max_retries", 4),
            ("retries", 1),
            ("cvvdp", None),
            ("diagnostic_gaps", ["no clock"]),
        ):
            with self.subTest(key=key):
                points = pairs()
                points[2]["b"][key] = value
                self.assertTrue(d.curve(points)["vetoes"])
        for key in d.DELAYS:
            p = pairs()[0]
            p["b"]["diagnostic"][key] = 0.111
            self.assertIn(key, d.limits(p))
        p = pairs()[0]
        p["matched_time"] = False
        self.assertIn("unmatched cost", d.limits(p))
        del p["a"]["retries"]
        self.assertTrue(d.limits(p))

    def test_denser_rate_request_and_complete_grid(self):
        data = d.curve(pairs(diff=0.01))
        self.assertEqual(data["midpoints"], [707, 1414, 2828])
        self.assertTrue(data["vetoes"])
        full = d.curve(pairs(diff=0.01, grid=(500, 707, 1000, 1414, 2000, 2828, 4000)))
        self.assertEqual(full["midpoints"], [])
        self.assertEqual(full["original"]["midpoints"], data["midpoints"])

    def test_aggregate_cannot_hide_a_losing_class(self):
        roster = {k: k for k in d.frozen.manifest.CLASSES}
        data = [p for k in roster for p in pairs(k, k, -0.07 if k == "grain" else 0.27)]
        result = d.summarize(data, roster)
        y = result["summary"]["xpsnr_y"]["pchip"]
        self.assertLess(y["mean"], -1)
        self.assertGreater(y["worst_class"], 1)
        self.assertTrue(result["vetoes"])
        self.assertTrue(d.summarize(data[:-4], roster)["vetoes"])
        good = [p for k in roster for p in pairs(k, k)]
        self.assertFalse(d.summarize(good, roster)["vetoes"])

    def test_thresholds_are_strict_and_outliers_signed(self):
        short = [p["b"] for p in pairs()]
        short[0]["frames"] -= 1
        with self.assertRaisesRegex(ValueError, "short title"):
            d.accuracy(short)
        points = [dict(pairs()[0]["b"], error_pct=x) for x in (1, 1, 1, 3)]
        self.assertEqual(d.accuracy(points)["vetoes"], ["median_abs", "p95_abs"])
        points = [dict(pairs()[0]["b"], error_pct=x) for x in [0] * 45 + [-6, 6]]
        data = d.accuracy(points)
        self.assertEqual((data["overshoot_gt5"], data["undershoot_gt5"]), (1, 1))
        self.assertEqual(len(data["vetoes"]), 1)

    def test_missing_host_and_no_go_open_no_inputs(self):
        settings = Namespace(
            no_go=None, run=[("time", "scores")] * 4, candidate="1" * 40, suite="2" * 64
        )
        with patch.object(d, "verify", side_effect=AssertionError):
            with self.assertRaisesRegex(ValueError, "five native runs"):
                d.review(settings)
            settings.no_go = "no qualifying development revision"
            with self.assertRaisesRegex(ValueError, "no-go"):
                d.review(settings)
            settings.candidate = settings.suite = settings.run = None
            self.assertFalse(d.review(settings)["qualification"])

    def test_distinct_placements_do_not_grant_automatic_release(self):
        def fake(host, budget):
            plan = {
                "host": host,
                "budget": budget,
                "mode": "frozen",
                "candidate_sha": "b" * 40,
                "suite_sha256": "e" * 64,
            }
            return (plan, {}), {"vetoes": []}

        data = [fake(h, t) for h in ("apple", "intel") for t in ("1T", "4T")]
        with self.assertRaisesRegex(ValueError, "incomplete native"):
            d.combine(data)
        data.append(fake("intel", "all"))
        result = d.combine(data)
        self.assertFalse(result["qualification"])
        self.assertEqual(result["disposition"], "requires independent review")
        data[1][1]["vetoes"].append("tail failure")
        self.assertEqual(d.combine(data)["disposition"], "blocked")


if __name__ == "__main__":
    unittest.main()
