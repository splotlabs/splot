# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from ablation import compare, join_receipts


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
