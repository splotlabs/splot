# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

import admitted as probe


def group():
    before = [
        {
            "display": i,
            "pts": 4,
            "group": 0,
            "kind": "Inter",
            "layer": min(1, i),
            "tlayer": 0,
            "flags": 0,
            "refs": 3,
            "primary": 0,
            "bits": bits,
            "complexity": 3,
            "min_complexity": 1,
        }
        for i, bits in enumerate((1, 9))
    ]
    return before, [{k: r[k] for k in probe.FIELDS} for r in before]


class Admission(unittest.TestCase):
    def test_equal_pts_and_wrong_reference_only_change_in_group_shares(self):
        a, b = group()
        self.assertEqual(probe.update(a, b, 8, "duration", 2), [1, 9])
        b[1]["refs"] = 17
        self.assertEqual(probe.reasons(a[1], b[1]), ("refs",))
        self.assertEqual(probe.update(a, b, 8, "duration", 1), [3, 7])
        self.assertEqual(probe.update(a, b, 8, "duration", 2), [5, 5])
        a[0]["bits"], a[1]["bits"] = 9, 1
        self.assertEqual(probe.update(a, b, 8, "duration", 1), [7, 3])
        self.assertEqual(probe.update(a, b, 8, "duration", 0), [9, 1])
        b[0]["display"] = 1
        with self.assertRaisesRegex(ValueError, "display"):
            probe.update(a, b, 8, "duration", 2)
        b[0].update(display=0, primary=7)
        b[1]["display"] = 0
        with self.assertRaisesRegex(ValueError, "display"):
            probe.update(a, b, 8, "duration", 2)

    def test_zero_mass_missing_local_and_repeated_rows(self):
        a, b = group()
        b[0]["primary"] = 2
        for r in b:
            r["complexity"] = None
        self.assertEqual(probe.update(a, b, 10, "layer", 2), [5, 5])
        b[0]["kind"] = "Display"
        self.assertEqual(probe.update(a, b, 10, "complexity", 2), [0, 10])
        a[0]["bits"] = a[1]["bits"] = 0
        self.assertEqual(probe.update(a, b, 10, "duration", 2), [0, 0])

    def test_large_sparse_mass_is_conserved(self):
        for total in (0, 1, 7, 2**64 - 1, 2 * (2**64 - 1)):
            for values in ([1], [1, 1], [9, 1], [0, 0], [0, 7, 0, 9]):
                shares = probe.distribute(total, values)
                self.assertEqual(sum(shares), total)
                self.assertEqual(shares, probe.distribute(total, [3 * v for v in values]))
                self.assertGreaterEqual(min(shares), 0)
        with self.assertRaises(ValueError):
            probe.distribute(0, [])

    def test_rejects_lost_group_or_unordered_input(self):
        a, b = group()
        for row in b:
            row.update(group=1, bits=8)
        with self.assertRaisesRegex(ValueError, "missing or reordered"):
            probe.evaluate(list(zip(a, b, strict=True)), "duration", 1, 8)


if __name__ == "__main__":
    unittest.main()
