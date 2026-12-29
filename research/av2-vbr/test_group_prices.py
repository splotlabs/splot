# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


import unittest
from math import isqrt as math_isqrt

from group_prices import MAX, error_units, grants, weights


def trace(bits, quality):
    first = [
        {
            "display": i,
            "kind": "Key" if i % 2 == 0 else "Inter",
            "flags": 512,
            "bits": v,
        }
        for i, v in enumerate(bits)
    ]
    lines = [
        f"group-error display={i} y={db} units={error_units('error', db)}"
        for i, db in enumerate(quality)
    ]
    return first, lines


class CheckPrices(unittest.TestCase):
    def test_exact_and_reordered(self):
        first, lines = trace([3, 5, 4, 4], [30, 30, 30, 30])
        k = math_isqrt(2 * error_units("error", 30) * (1 << 48) // 8)
        text = "\n".join(
            lines[::-1]
            + [
                f"group-price start=2 end=4 factor={k}",
                f"group-price start=0 end=2 factor={k}",
                "group-value applied=true",
            ]
        )
        self.assertEqual(weights(first, "error", text), [r["bits"] * k for r in first])
        meta = {
            "experiment": {"SPLOT_RND_GROUP": "error"},
            "target_kbps": 96,
            "fps": "30",
        }
        end = [dict(r, grant=800 * r["bits"]) for r in first]
        grants(first, end, meta, text)
        end[0]["grant"] += 1
        self.assertRaises(ValueError, grants, first, end, meta, text)
        for bad in (
            text.replace("display=0", "display=3"),
            text.replace("y=30", "y=10"),
            text.replace(f"factor={k}", "factor=0"),
            text.replace("true", "false"),
        ):
            self.assertRaises(ValueError, weights, first, "error", bad)

    def test_no_partial_updates(self):
        for db in (float("inf"), float("nan"), -1):
            first, lines = trace([3, 5, 4, 4], [30, 30, db, db])
            self.assertEqual(
                weights(
                    first, "error", "\n".join(lines + ["group-value applied=false"])
                ),
                [3, 5, 4, 4],
            )
        first, lines = trace([3, 5, 4, 4], [30, 30, 30, 30])
        first[2]["flags"] = 0
        self.assertEqual(
            weights(first, "error", "\n".join(lines + ["group-value applied=false"])),
            [3, 5, 4, 4],
        )

    def test_half_and_endpoints(self):
        for q in range(0, 115, 6):
            self.assertEqual(error_units("error", q), 2 * error_units("error", q + 6))
        self.assertEqual(error_units("error", 30.125), error_units("error", 30.25))
        self.assertEqual(error_units("error", float("nan")), MAX)
        self.assertEqual(error_units("time", float("nan")), 1)
        self.assertRaises(ValueError, error_units, "unmapped", 8)
