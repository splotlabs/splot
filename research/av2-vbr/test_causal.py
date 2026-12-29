# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import unittest

import numpy as np

from causal import BASE, evaluate, previous, report
from step_fit import Samples


def sample(values):
    return [("source", "s", i, 1, v, 100, 100, 1.0, 1, True) for i, v in enumerate(values)]


class Feedback(unittest.TestCase):
    def test_only_committed_data(self):
        ds = Samples(sample([180, 180, 180, 180]))
        changed = Samples(sample([180, 180, 1, 1]))
        preds = dict(evaluate(ds))
        for rule, p in evaluate(changed):
            np.testing.assert_array_equal(p[:3], preds[rule][:3])
            self.assertEqual(p[0], 100)
        self.assertNotEqual(preds["feedback", 0.25, 0.25, 0][-1], 100)
        np.testing.assert_array_equal(preds[BASE], [100] * 4)

    def test_no_carry(self):
        for flag, value in [(1, "b"), (6, 0), (8, 0), (9, False)]:
            data = sample([200, 200, 100, 100])
            for i in [2, 3] if flag == 1 else [2]:
                row = list(data[i])
                row[flag] = value
                data[i] = tuple(row)
            ds = Samples(data)
            self.assertFalse(previous(ds)[2])
            for _, p in evaluate(ds):
                self.assertEqual(p[2], 100)
                self.assertEqual(p[3], 100)
        ds = Samples(sample([200, 200, 100, 100]))
        self.assertFalse(previous(Samples(ds.rows[:1] + ds.rows[2:]))[1])
        with self.assertRaises(ValueError):
            previous(Samples(ds.rows[::-1]))
        with self.assertRaises(ValueError):
            report(ds, ds)

    def test_limits_and_mixed_steps(self):
        rows = sample([1, 2**40, 1, 2**40])
        rows.extend(
            [
                ("source", "s", 4, 2, 999, 1, 1, 1.0e-6, 1, True),
                ("source", "s", 4, 2, 999, 9, 10, 1.0e6, 1, True),
            ]
        )
        ds = Samples(rows)
        for _, p in evaluate(ds):
            self.assertTrue(np.all(p >= ds.sl / 2))
            self.assertTrue(np.all(p <= ds.sl * 2))
            self.assertEqual(len(p), 5)
