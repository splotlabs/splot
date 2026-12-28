# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from ledger_oracle import allocate, target


class Oracle(unittest.TestCase):
    def test_equal_groups(self):
        self.assertEqual(list(allocate(1000, [1] * 4, [0] * 4)), [250] * 4)
        self.assertEqual(list(allocate(1000 - 400, [1] * 3, [0] * 3)), [200] * 3)
        self.assertEqual(list(allocate(1000 - 100, [1] * 3, [0] * 3)), [300] * 3)

    def test_duration(self):
        self.assertEqual(target(1000, 30000, 30000, 1001), 1001000000)
        self.assertEqual(target(1000, 60000, 60000, 1001), 1001000000)
        self.assertEqual(target(1, 1, 2000, 1), 1)
        self.assertEqual(target(1, 1, 2001, 1), 0)

    def test_caps_and_negative(self):
        self.assertEqual(list(allocate(-2, [1], [1])), [0])
        self.assertEqual(list(allocate(12, [4, 3], [8, 8])), [6, 6])
        self.assertEqual(list(allocate(12, [100, 1], [0, 0], cap=9)), [9, 3])
        self.assertEqual(list(allocate(12, [1, 100], [0, 0], cap=9)), [3, 9])
        self.assertEqual(list(allocate(21, [1, 100], [0, 0], cap=9)), [9, 9])
        self.assertEqual(list(allocate(10, [0, 0, 0], [0] * 3)), [3, 3, 4])
        self.assertEqual(list(allocate(10, [1, 0, 1], [1, 2, 1])), [4, 2, 4])
        self.assertEqual(list(allocate(10, [], [])), [])
