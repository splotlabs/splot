# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Analytic controls and known failure cases. Run python3 -B independent/test_check_bd.py."""

import unittest
from collections import Counter

from check_bd import IDENTITY, error, midpoints, validate_identity, verify_fields
from sensitivity import bd_rate, interpolate, packet_ratios


def curve(rates, qualities=(30, 31, 32, 33)):
    return [
        {
            "actual_kbps": r,
            "xpsnr_y": q,
            "payload_bits": r * 3200,
            "peak_bits": r * 64,
            "p95_bits": r * 48,
        }
        for r, q in zip(rates, qualities, strict=True)
    ]


class Arithmetic(unittest.TestCase):
    def test_constant_ratio_and_reverse(self):
        for n in (4, 7):
            x = [30 + i / 2 for i in range(n)]
            a, b = (curve([base * 2**i for i in range(n)], x) for base in (100, 90))
            for method in ("pchip", "cubic"):
                self.assertAlmostEqual(bd_rate(a, b)[method], -10)
                self.assertAlmostEqual(bd_rate(b, a)[method], 100 / 9)

    def test_coverage_and_partial_knots(self):
        a, b = curve([100, 200, 400, 800]), curve([200, 400, 800, 1600], [31, 32, 33, 34])
        same = bd_rate(a, b)
        self.assertEqual((same["lo"], same["hi"], same["coverage"]), (31, 33, 0.5))
        self.assertAlmostEqual(same["pchip"], 0)
        b[-1]["xpsnr_y"] = 34.01
        with self.assertRaisesRegex(ValueError, "insufficient"):
            bd_rate(a, b)

    def test_cubic_crosses_only_inside_a_segment(self):
        # Both average deltas agree. The fitted cubic alone overshoots near the first interval.
        score = bd_rate(curve([100, 200, 400, 800]), curve([99, 198, 380, 792]))
        self.assertAlmostEqual(score["pchip"], -2.51936521525836)
        self.assertAlmostEqual(score["pchip"], score["cubic"])
        self.assertFalse(score["crossing"])
        self.assertTrue(score["cubic_crossing"] and score["densify"])

    def test_fit_reverses_despite_increasing_samples(self):
        arm = curve([100, 200, 400, 800], [30, 31, 32, 40])
        score = bd_rate(arm, arm)
        self.assertTrue(score["cubic_turnback"])
        self.assertGreater(score["largest_gap"], 0.79)
        self.assertFalse(score["crossing"] or score["cubic_crossing"])

    def test_signed_changes_and_duplicate_rejection(self):
        a = curve([100, 200, 400, 800])
        score = bd_rate(a, curve([95, 202, 376, 776]))
        self.assertTrue(score["crossing"])
        self.assertAlmostEqual(score["pchip"], -2.92545185278757)
        for arm in [
            a[:-1],
            curve([100, 100, 200, 300]),
            curve([100, 90, 200, 300]),
            curve([100, 200, 300, 400], [28, 29, 30, float("inf")]),
        ]:
            with self.assertRaises(ValueError):
                bd_rate(a, arm)

    def test_disjoint_rate_can_have_common_quality(self):
        a, b = curve([100, 200, 400, 800]), curve([1000, 2000, 4000, 8000])
        self.assertAlmostEqual(bd_rate(a, b)["pchip"], 900)
        with self.assertRaisesRegex(ValueError, "interval"):
            packet_ratios(a, b)

    def test_nominal_ratio_can_falsely_pass_or_fail(self):
        a = curve([48, 96, 192, 384])
        high = curve([96, 192, 384, 768], [31, 32, 33, 34])
        low = curve([24, 48, 96, 192], [29, 30, 31, 32])
        for r, q in zip(low, a, strict=True):
            r.update(peak_bits=q["peak_bits"], p95_bits=q["p95_bits"])
        for arm, nominal, shared in [(high, 2, 1), (low, 1, 2)]:
            out = packet_ratios(a, arm)
            self.assertEqual((out["common_knots"], out["exact_knots"]), (3, 3))
            for metric in ("peak_ratio", "packet95_ratio"):
                self.assertEqual(out["same_target_" + metric], nominal)
                self.assertEqual(out["common_" + metric], shared)

    def test_linear_in_log_payload(self):
        self.assertAlmostEqual(interpolate([100, 400], [1, 3], 200), 2)
        anchor = interpolate(
            [121.6625, 133.135, 218.16, 389.595],
            [23.00875, 27.709443, 40.017723, 58.863477],
            144.4575,
        )
        self.assertAlmostEqual(29.789347 - anchor, 0.046, places=3)
        with self.assertRaises(ValueError):
            interpolate([100, 400], [1, 3], 401)


class Validation(unittest.TestCase):
    def test_registered_points(self):
        self.assertEqual(midpoints([48, 96, 192, 384]), [68, 136, 272])
        self.assertEqual(midpoints([250, 354, 500, 707, 1000, 1414, 2000]), [])
        for rates in ([48, 68, 96, 192, 384], [48, 68, 96, 136, 192, 273, 384]):
            with self.assertRaises(ValueError):
                midpoints(rates)

    def test_same_change_on_both_sides_is_invalid(self):
        p = dict.fromkeys(IDENTITY, "source")
        for field in ("input_sha256", "keys", "scorer_sha256", "fps"):
            arm = [p, p, dict(p, **{field: "different"}), p]
            with self.assertRaisesRegex(ValueError, field):
                validate_identity(arm, arm)

    def test_rational_duration_and_invalid_claim(self):
        r = {
            "id": "x",
            "fps": "30000/1001",
            "frames": 30,
            "payload_bits": 1001000,
            "actual_kbps": 1000,
            "target_kbps": 1000,
            "error_pct": 0,
        }
        self.assertEqual(error(r), 0)
        with self.assertRaises(ValueError):
            error(dict(r, payload_bits=1001008))
        row = {
            "source": "x",
            "content": "auto",
            "preset": 8,
            "keyint": 120,
            "metric": "xpsnr_y",
            "cubic_crossing": "False",
        }
        with self.assertRaisesRegex(ValueError, "cubic_crossing"):
            verify_fields(row, {"cubic_crossing": True}, Counter())


if __name__ == "__main__":
    unittest.main()
