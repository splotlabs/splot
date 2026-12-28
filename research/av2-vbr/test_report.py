# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from report import errors, estimate, extra_points, pooled, quality_gate, within_cost


class Evidence(unittest.TestCase):
    def row(self, name, p, c=None):
        metric = {
            "pchip": p,
            "cubic": p if c is None else c,
            "sign_conflict": c is not None and p * c < 0,
        }
        return {
            "class": name[0],
            "title_id": name,
            "metrics": {k: metric for k in ("xpsnr_y", "xpsnr_611", "ssimulacra2", "cvvdp")},
        }

    def test_strata(self):
        score = estimate({"a": [-2] * 9, "b": [4]})
        self.assertEqual(score["mean"], 1)
        self.assertEqual(score["ci95"], [1, 1])
        self.assertEqual(extra_points([250, 500, 1000, 2000]), [354, 707, 1414])

    def test_lost_and_inconclusive_results_remain_visible(self):
        def judge(rows):
            return quality_gate(
                {
                    k: pooled(
                        rows,
                        k,
                        ["a", "b"],
                        roster={"a1": "a", "b1": "b", **({"a2": "a"} if len(rows) > 2 else {})},
                    )
                    for k in self.row("a0", 0)["metrics"]
                }
            )

        a, b = self.row("a1", -2), self.row("b1", -3)
        self.assertEqual(judge([a, b]), [])
        for rows in (
            [a],
            [self.row("a1", 2), self.row("b1", -9)],
            [a, self.row("b1", -1, 1)],
            [a, b, self.row("a2", 9)],
            [a, b, self.row("a2", 2), self.row("b2", 3)],
            [a, {**b, "unmatched_cost": [4]}],
            [a, {**b, "midpoints": [500]}],
        ):
            self.assertTrue(judge(rows))
        with self.assertRaises(ValueError):
            judge([a, b, b])

    def test_timing_and_outliers(self):
        a = {"wall_s": 1, "cpu_s": 3}
        self.assertTrue(within_cost(a, dict(a, cpu_s=3.15)))
        for b in (dict(a, cpu_s=3.16), dict(a, wall_s=0.93), dict(a, cpu_s=float("nan"))):
            self.assertFalse(within_cost(a, b))
        stats = errors([{"error_pct": x, "target_kbps": 5, "id": "x"} for x in (-7, -5, 2, 6)])
        self.assertEqual(
            (stats["median_abs"], stats["p95_abs"], len(stats["outliers"])), (5.5, 7, 2)
        )
