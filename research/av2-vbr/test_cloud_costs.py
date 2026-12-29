# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from cloud_costs import status


class Attempts(unittest.TestCase):
    def test_decisions(self):
        clean = {"faults": []}
        bad = {"faults": ["noise"]}
        blocked = {"blocked": "no clean batch"}
        self.assertEqual(status([bad] * 3, blocked), "blocked")
        self.assertEqual(status([bad, bad, clean], {"matched_time": False}), "unmatched")
        self.assertEqual(status([clean], {"matched_time": True}), "costs within 5%")
        for history, decision in (
            ([], blocked),
            ([bad, bad], blocked),
            ([bad] * 4, blocked),
            ([bad] * 3, {"matched_time": True}),
            ([clean, bad, clean], {"matched_time": True}),
            ([clean], blocked),
            ([clean], {"matched_time": 1}),
        ):
            with self.assertRaises(ValueError):
                status(history, decision)
