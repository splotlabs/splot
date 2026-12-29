# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


import unittest

import numpy as np

from causal import previous
from role_history import evaluate, groups, report, role_history
from step_fit import Samples


def rows(name="x", count=4):
    return [
        (
            name,
            name + "id",
            2 * i,
            2,
            220 if tier == 1 else 40,
            100,
            100,
            1.0,
            tier,
            True,
        )
        for i in range(count)
        for tier in (1, 2)
    ]


def scale(sample, h=0):
    ds = Samples(sample)
    return dict(groups(ds, previous(ds), 1.0, h))["scale", 1.0, 1.0, 1.0, h]


class Histories(unittest.TestCase):
    def test_role_prices_and_clipping(self):
        data = rows()
        np.testing.assert_array_equal(scale(data), [200, 250, 250, 250])
        np.testing.assert_array_equal(scale(data, 100), [200] * 4)
        np.testing.assert_array_equal(scale(data, 64), [200, 300, 300, 300])
        data[4] = (*data[4][:4], 20, *data[4][5:])
        np.testing.assert_array_equal(scale(data), [200, 250, 250, 100])

    def test_first_observation_and_empty_roles(self):
        ratio = np.full((4, 4), np.nan)
        ratio[:2, 1] = [2, 0]
        seen = role_history([False, True, True, True], ratio)
        self.assertTrue(np.all(np.isnan(seen[0])))
        self.assertTrue(np.all(np.isnan(seen[:, :, 2])))
        self.assertEqual(seen[1, 0, 1], 2)
        self.assertEqual(seen[2, 0, 1], 1.75)
        self.assertEqual(seen[3, 0, 1], 1.75)

    def test_invalid_pointer_and_key_reset(self):
        for tier, match in ((1, False), (0, True)):
            data = rows()
            data[2] = (*data[2][:8], tier, match)
            np.testing.assert_array_equal(scale(data), [200, 200, 200, 250])
        data = rows() + rows("y")
        np.testing.assert_array_equal(scale(data), [200, 250, 250, 250] * 2)

    def test_unused_future_and_gaps(self):
        data = rows()
        data[6] = (*data[6][:4], 99000, *data[6][5:])
        np.testing.assert_array_equal(scale(data), scale(rows()))
        np.testing.assert_array_equal(scale(data[:2] + data[4:]), [200, 200, 250])
        with self.assertRaises(ValueError):
            next(evaluate(Samples([(*data[0][:8], 4, True)])))

    def test_calibration_only(self):
        train = Samples(rows("a") + rows("b") + rows("c"))
        test = Samples(rows("d"))
        got = report(train, test)
        self.assertEqual(len(got["folds"]), 12)
        self.assertEqual(len(got["titles"]), 4)
        with self.assertRaises(ValueError):
            report(train, train)
