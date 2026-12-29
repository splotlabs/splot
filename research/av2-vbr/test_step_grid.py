# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


import unittest

import numpy as np

from step_grid import first_fit, sample, sweep


class Prices(unittest.TestCase):
    def test_ties_and_reversals(self):
        for v, n in [([1], 1), ([5, 5, 4, 4, 3], 3), ([3, 2, 2, 2], 2)]:
            self.assertEqual(first_fit(np.array(v)), n)
        for v in ([1, 2], [1, 0], [1, np.nan], [np.inf, 1]):
            with self.assertRaises(ValueError):
                first_fit(np.array(v))

    def test_both_depths(self):
        table = {(d, q): q for d in (8, 10) for q in range(1, 304)}
        self.assertEqual(len(sweep(table, [1, 255])), 8)
        for bad in [0, 256]:
            with self.assertRaises(ValueError):
                sweep(table, [bad])

    def test_header_and_unobserved(self):
        ds = sample([None, 1, 2, 4, 8], 2, 64)
        rule = {
            "h": 64,
            "exponent": 0.5,
            "division": "tier",
            "pooled": 1,
            "scale": [1] * 4,
        }
        contribution = ds.predict(rule)
        self.assertTrue(np.all(np.isfinite(contribution)))
        ds.probe.fill(64)
        np.testing.assert_array_equal(ds.predict(rule), ds.sl)
