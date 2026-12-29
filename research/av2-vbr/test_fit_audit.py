# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Regression checks for exhaustive replay of live window prices."""

import unittest

from fit_audit import parse


def record(**change):
    fields = {
        "index": 2,
        "display": 4,
        "count": 2,
        "max": 279,
        "budget": 1005,
        "base": 133,
        "best": 129,
        "feasible": 1,
        "selected": 974,
        "best_bits": 1005,
        "low": 50,
        "jumps": 2,
        "ties": 1,
        "peak": 1,
        "misses": 1,
        "skipped": 4,
    }
    fields.update(change)
    return "domain " + " ".join(f"{key}={value}" for key, value in fields.items())


class DomainTests(unittest.TestCase):
    def test_exact_fallback_and_skipped_tie(self):
        self.assertEqual(parse(record(), 8)["best"], 129)
        row = parse(
            record(
                max=327,
                base=327,
                best=327,
                feasible=0,
                selected=70,
                best_bits=70,
                budget=49,
            ),
            10,
        )
        self.assertEqual(row["low"], 50)

    def test_reject_inconsistent_prices(self):
        for change in (
            {"feasible": 0},
            {"selected": 3},
            {"best": 134},
            {"peak": 0},
            {"jumps": 0, "peak": 0},
            {"ties": 277},
            {"misses": 0},
            {"best_bits": 1006},
            {"base": 129},
            {"count": 0},
            {"index": -1},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                parse(record(**change), 8)

    def test_reject_invalid_bounds_and_duplicate_field(self):
        with self.assertRaises(ValueError):
            parse(record(), 10)
        with self.assertRaises(ValueError):
            parse(record() + " selected=974", 8)
