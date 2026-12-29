# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import unittest
from fractions import Fraction

from legacy_rows import shares


class Receipt(unittest.TestCase):
    def test_fractional_rate_and_first_crossing(self):
        fps = Fraction(30000, 1001)
        p = [3200] * 9
        r = shares(p, [400] * 9, 9, fps, 96)
        self.assertAlmostEqual(r["budget9"], 100000 / 1001)
        self.assertNotIn("first_over", r)
        self.assertEqual(shares(p, [400] * 9, 9, fps, 85)["first_over"], 8)
        self.assertNotIn("first_over", shares([3200], [400], 1, Fraction(30), 96))
        self.assertEqual(shares([3200], [400], 1, Fraction(30), None), {})

    def test_reject_redistribution_or_truncation(self):
        for sizes, ref, count in (
            ([40, 80], [10, 5], 2),
            ([40], [5], 2),
            ([40], [5, 0], 1),
            ([0], [0], 1),
        ):
            with self.assertRaises(ValueError):
                shares(sizes, ref, count, Fraction(30), 20)
