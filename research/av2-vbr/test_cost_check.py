# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


import unittest

from cost_check import METRICS, ORDER, summarize, verify_pair


def batch(a, b, noise=False):
    return [
        {
            "order": i,
            "side": s,
            "point": a if s == "a" else b,
            "ivf_sha256": "sha",
            "wall_s": 1 if s == "a" else 1.04 if noise else 1,
            "cpu_s": 1.0,
            "peak_kib": 100,
            "faults": "A/A noise exceeds 3%" if noise else "",
        }
        for i, s in ORDER
    ]


def args(n=0):
    raw = {(str(i), "aa"): batch("a", "a", True) for i in range(n)}
    row = {
        prefix + "_" + metric: ""
        for prefix in ("a", "b", "paired", "ratio")
        for metric in METRICS
    }
    row.update(
        status="blocked",
        batches=min(3, n + 1),
        aa_noise="0.04 " * n,
        faults="A/A noise exceeds 3% " * n,
    )
    a, b = ("a", "sha"), ("b", "sha")
    if n < 3:
        raw[str(n), "aa"] = batch("a", "a")
        test = raw[str(n), "ab"] = batch("a", "b")
        row.update(summarize(test, a, b)[0])
        row.update(status="costs within 5%", aa_noise=row["aa_noise"] + "0")
    return row, raw, a, b


class PortableCosts(unittest.TestCase):
    def test_retries_and_warmups(self):
        for i in range(4):
            row, raw, a, b = args(i)
            for batch in raw.values():
                batch[0]["wall_s"] = 10
            self.assertEqual(verify_pair(row, raw, a, b), row["status"])

    def test_incomplete_or_wrong_stream(self):
        for key, bad in (
            ("point", "a"),
            ("ivf_sha256", "other"),
            ("order", "4"),
            ("cpu_s", float("inf")),
        ):
            row, raw, a, b = args()
            raw["0", "ab"][1][key] = bad
            self.assertRaises(ValueError, verify_pair, row, raw, a, b)
        row, raw, a, b = args(3)
        row["a_cpu_s"] = 1
        self.assertRaises(ValueError, verify_pair, row, raw, a, b)

    def test_independent_ratio_gate(self):
        row, raw, a, b = args()
        ab = raw["0", "ab"]
        for d in ab:
            d["wall_s"] = ([1, 1, 1, 9, 9] if d["side"] == "a" else [1, 9, 9, 1, 1])[
                int(d["order"])
            ]
        summary, _ = summarize(ab, a, b)
        row.update(summary)
        self.assertEqual(row["ratio_wall_s"], 1)
        self.assertGreater(row["paired_wall_s"], 1.05)
        row["status"] = "unmatched"
        self.assertEqual(verify_pair(row, raw, a, b), "unmatched")
