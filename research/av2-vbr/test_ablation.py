# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from ablation import bursts, compare, join_receipts
from report import missing_points, rd_pair


def curve(name=""):
    return [
        {
            "arm": name,
            "title_id": "clip",
            "source": "clip",
            "content": "auto",
            "keys": "0",
            "keyint": "120",
            "preset": "8",
            "passes": "2",
            "threads": "1",
            "target_kbps": str(rate),
            "frames": "96",
            "fps": "30",
            "depth": "10",
            "width": "192",
            "height": "128",
            "actual_kbps": str(rate),
            "error_pct": "0",
            "peak_bits": "2048",
            "p95_bits": "512",
            "q1_count": "0",
            "input_sha256": "ab" * 32,
            "raw_sha256": "cc" * 32,
            "scorer_sha256": "cd" * 32,
            "split": "dev",
            "engine": "splot",
            "xpsnr_y": str(30 + i),
            "xpsnr_611": str(33 + i),
            "psnr_y": str(35 + i),
        }
        for i, rate in enumerate((48, 96, 192, 384))
    ]


class Comparison(unittest.TestCase):
    def test_require_the_actual_decoder_receipt(self):
        fix = {"id": "title", "frames": "130", "ivf_sha256": "a", "raw_sha256": "b"}
        base = [{**fix, "raw_sha256": ""}]
        join_receipts(base, [fix])
        self.assertEqual(base[0], fix)
        for records in ([fix, fix], [], [{**fix, "ivf_sha256": "c"}], [{**fix, "raw_sha256": "c"}]):
            with self.assertRaises(ValueError):
                join_receipts(base, records)

    def compare(self, rows):
        return list(compare(curve(), rows, "stock", 2, [48, 96, 192, 384]))

    def test_equal_rate_and_payload(self):
        rows = curve("trial")
        for r in rows:
            r.update(actual_kbps=str(float(r["target_kbps"]) * 0.96), error_pct="-4")
        for point in self.compare(rows):
            self.assertAlmostEqual(point["pchip"], -4)
            self.assertAlmostEqual(point["cubic"], -4)
            self.assertEqual(point["median_abs"], 4)

    def test_incomplete_or_different(self):
        self.assertIn("incomplete", self.compare(curve("trial")[1:])[0]["invalid"])
        for field in ("keys", "input_sha256", "scorer_sha256", "fps", "saturated", "raw_sha256"):
            rows = curve("trial")
            rows[2][field] = "True" if field == "saturated" else ""
            for row in self.compare(rows):
                self.assertIn("invalid", row)

    def test_reject_other_splits(self):
        rows = curve("trial")
        rows[0]["split"] = "sealed"
        with self.assertRaises(ValueError):
            self.compare(rows)

    def test_equal_bursts_can_look_unequal_at_nominal_targets(self):
        for scale, multiplier, expected in [(2, 2, 1), (0.5, 1, 2)]:
            a, b = curve(), curve("test")
            for x, y in zip(a, b, strict=True):
                r = int(x["target_kbps"])
                x.update(peak_bits=64 * r, p95_bits=48 * r)
                y.update(
                    peak_bits=64 * r * multiplier,
                    p95_bits=48 * r * multiplier,
                    actual_kbps=r * scale,
                )
            info = bursts(a, b)
            self.assertEqual(info["exact_knots"], 3)
            for label in ["peak_ratio", "packet95_ratio"]:
                self.assertEqual(info["same_target_" + label], multiplier)
                self.assertEqual(info["common_" + label], expected)

    def test_no_packet_extrapolation(self):
        a, b = curve(), curve()
        for t in b:
            t["actual_kbps"] = float(t["actual_kbps"]) * 8
        self.assertIn("burst_invalid", bursts(a, b))

    def test_identical_cross_arm_substitution_fails(self):
        for field in ("input_sha256", "keys", "scorer_sha256", "fps"):
            a, b = curve(), curve("test")
            a[1][field] = b[1][field] = "changed"
            with self.assertRaisesRegex(ValueError, field):
                rd_pair(a, b)

    def test_partial_densification_is_not_complete(self):
        original = [48, 96, 192, 384]
        rates = [48, 68, 96, 192, 384]
        for dense in (False, True):
            self.assertEqual(missing_points(rates, dense, original), [136, 272])
            with self.assertRaises(ValueError):
                missing_points(rates, dense)
        self.assertEqual(missing_points([48, 68, 96, 136, 192, 272, 384], True), [])
        with self.assertRaises(ValueError):
            missing_points([48, 68, 96, 136, 192, 273, 384], True)

    def test_absent_title_and_trial_remain_in_the_report(self):
        roster = [curve("test")[0], {**curve("test")[0], "source": "absent"}, curve("missing")[0]]
        result = list(compare(curve(), curve("test"), "stock", 2, [48, 96, 192, 384], roster))
        self.assertEqual(sum("invalid" in item for item in result), 6)
        self.assertTrue(all(item["roster_checked"] for item in result))

    def test_cubic_only_crossing(self):
        a, b = curve(), curve()
        for x, y, p, q in zip(a, b, [100, 200, 400, 800], [99, 198, 380, 792], strict=True):
            x["actual_kbps"] = p
            y["actual_kbps"] = q
        result = rd_pair(a, b, metrics=["xpsnr_y"])
        quality = result["metrics"]["xpsnr_y"]
        self.assertFalse(quality["crossing"])
        self.assertTrue(quality["cubic_crossing"])
        self.assertEqual(result["midpoints"], [68, 136, 272])
