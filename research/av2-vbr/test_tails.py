# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import itertools
import unittest

from tails import LENGTHS, indices


class Tails(unittest.TestCase):
    def test_exact_prefixes_and_reflections(self):
        for n in LENGTHS:
            x = indices(96, n)
            self.assertEqual(len(x), n)
            self.assertEqual(x[:96], list(range(min(96, n))))
            self.assertTrue(all(0 <= j < 96 for j in x))
            self.assertTrue(all(abs(i - j) == 1 for i, j in itertools.pairwise(x)))
        self.assertEqual(indices(3, 5), [0, 1, 2, 1, 0])
        for n in (0, -1, 6):
            with self.assertRaises(ValueError):
                indices(3, n)
