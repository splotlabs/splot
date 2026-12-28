# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from augment import expand
from test_ablation import curve

RATES = [48, 96, 192, 384]


class Intermediate(unittest.TestCase):
    def setUp(self):
        self.base = [{**r, "ivf_sha256": "ab" * 32} for r in curve()]
        self.mid = [
            {**self.base[0], "target_kbps": str(r), "error_pct": "-0.7"} for r in [68, 136, 272]
        ]

    def test_strictly_additional_targets(self):
        points = list(expand(self.base, self.mid, RATES, "stock"))
        self.assertEqual([int(r["target_kbps"]) for r in points], [48, 68, 96, 136, 192, 272, 384])
        self.assertEqual(points[1]["error_pct"], -0.7)
        for group in (self.mid[1:], self.mid * 2, [self.mid[0], *self.mid[:2]], self.base):
            with self.assertRaises(ValueError):
                list(expand(self.base, group, RATES, "stock"))

    def test_ambiguous_or_unverified_data(self):
        for field, value in (
            ("exe_sha256", "cd" * 31),
            ("raw_sha256", ""),
            ("fps", "24"),
            ("error_pct", "-1+2"),
            ("error_pct", "-inf"),
        ):
            with self.subTest(field=field), self.assertRaises(ValueError):
                list(
                    expand(
                        self.base, [{**self.mid[0], field: value}, *self.mid[1:]], RATES, "stock"
                    )
                )
