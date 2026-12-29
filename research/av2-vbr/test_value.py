# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


import unittest

from value_test import CUT, LENGTH, compare


class Price(unittest.TestCase):
    def setUp(self):
        def unit(price, y):
            return [price] * LENGTH, [y] * LENGTH

        self.left = unit(500, 35)
        self.center = unit(750, 38)
        self.right = unit(1000, 40)

    def test_equal_derivative(self):
        v = compare(self.center, self.left, self.center, self.right)
        self.assertAlmostEqual(v["gain_ratio"], 1)
        for label in ("bits", "quality", "duration"):
            self.assertAlmostEqual(v[label + "_log_error"], 0)
            self.assertAlmostEqual(
                v[label + "_tail_pct"], 100 * (LENGTH - CUT) / LENGTH
            )

    def test_error_increases_the_price(self):
        self.center[1][CUT:] = [18] * (LENGTH - CUT)
        v = compare(self.center, self.left, self.center, self.right)
        self.assertAlmostEqual(v["quality_marginal"], 10)
        self.assertAlmostEqual(v["duration_marginal"], 1)
        self.assertGreater(v["quality_tail_pct"], v["duration_tail_pct"])

    def test_flat_or_reversed_secant(self):
        for a, b in [(self.right, self.left), (self.left, self.left)]:
            v = compare(self.center, a, self.center, b)
            self.assertIsNone(v["gain_ratio"])
            self.assertIsNone(v["quality_direction"])
