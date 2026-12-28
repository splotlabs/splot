# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

import numpy as np

from step_fit import Samples, blend, train


class Fit(unittest.TestCase):
    def setUp(self):
        self.rows = [
            (t, t + str(i), 0, 2, int(2 * p * x), 1000, p, x, j, True)
            for t in ["a", "b", "c"]
            for i, x in enumerate((0.25, 1.0, 2.0, 4.0))
            for j, p in enumerate((80, 160))
        ]
        self.ds = Samples(self.rows)

    def test_exact_ratio(self):
        rule, cv = train(self.ds)
        self.assertAlmostEqual(cv[0]["mae"], 0)
        self.assertAlmostEqual(rule["pooled"], 2)
        self.assertEqual(rule["exponent"], 1)
        self.assertEqual(rule["weight"], 1)
        np.testing.assert_allclose(self.ds.predict(rule), self.ds.sy)

    def test_no_information(self):
        ds = self.ds
        rule = ds.train(ds.title == "a", 0, 1, "tier")
        self.assertIsNone(rule["pooled"])
        np.testing.assert_array_equal(ds.predict(rule), ds.sl)
        np.testing.assert_array_equal(ds.predict(ds.train(ds.title != "a", 512, 1, "tier")), ds.sl)
        self.assertRaises(ValueError, train, Samples(self.rows[:16]))
        self.assertRaises(ValueError, blend, ds.sl, ds.sy, -0.01)

    def test_contributions(self):
        ds = self.ds
        rule = {"h": 80, "division": "pooled", "scale": [3.0] * 4, "pooled": 3.0, "exponent": 1.0}
        self.assertEqual(ds.predict(rule)[0], 1000 + 80 + 3 * 80 / 4)
        self.assertEqual(len(ds.sy), 12)
        self.assertTrue(np.all(ds.match_group))
        self.assertEqual(ds.summary(ds.sy)["worst"], 0)
        for w in [0, 0.25, 0.5, 1.0]:
            est = blend(ds.sl, ds.predict(rule), w)
            self.assertTrue(np.all(np.diff(est[:4]) >= 0))
            with self.subTest(w=w):
                np.testing.assert_array_equal(blend(ds.sl, ds.sl, w), ds.sl)

    def test_corrupt_rows(self):
        damaged = list(self.rows)
        a = list(damaged[0])
        a[7] = 0
        damaged[0] = tuple(a)
        self.assertRaises(ValueError, Samples, damaged)
        self.assertRaises(ValueError, self.ds.category, "unknown")
