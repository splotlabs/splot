# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import itertools
import unittest

import numpy as np

from confidence import RULES, Stream, blend, choose, gate, log_rows, normalized, spans

EDGE_LINE = "edge pass=1 display=0 raw_n=8 raw_d=40 raw_c=30 raw_hi=2 scaled_n=2 scaled_d=10 scaled_c=6 scaled_hi=1"
CACHE_LINE = "cached pass=1 display=0 reference=18446744073709551615 n=3 intra=90 vis_n=3 visibility=5 pairs=0 cost=0 error=0 inter=0 motion=0 best=0"


def data(probe):
    return [
        log_rows(EDGE_LINE + "\n" + CACHE_LINE, 1)[0]
        | {
            "title": "example",
            "id": "stream",
            "depth": 8,
            "display": i,
            "probe": v,
            "flags": 0,
            "label": v + 1,
            "match": 1,
            "complexity": i * 2,
            "group": i // 2 * 2,
        }
        for i, v in enumerate(probe)
    ]


class Evidence(unittest.TestCase):
    def test_alignment(self):
        for text in [
            EDGE_LINE,
            EDGE_LINE + "\n" + EDGE_LINE + "\n" + CACHE_LINE,
            EDGE_LINE + "\n" + CACHE_LINE.replace("display=0", "display=1"),
            EDGE_LINE + "\n" + CACHE_LINE.replace("error=0", "error=4"),
            EDGE_LINE + "\n" + CACHE_LINE.replace("pairs=0", "pairs=2"),
            EDGE_LINE.replace("raw_hi=2", "raw_hi=9") + "\n" + CACHE_LINE,
        ]:
            with self.assertRaises(ValueError):
                log_rows(text, 1)

    def test_missing_is_distinct(self):
        a = data([1])[0]
        self.assertEqual(gate(a)["mse"], 0)
        self.assertEqual(gate(a | {"pairs": 3})["mse"], 1)
        self.assertEqual(gate(a | {"flags": 64})["mse"], 1)
        self.assertEqual(gate(a | {"flags": 4})["scene"], 0)
        self.assertEqual(gate(a | {"flags": 2})["scene"], 0.5)
        self.assertEqual(gate(a | {"scaled_n": 0})["gradient"], 0)

    def test_normalization(self):
        for invalid in [[], [0, -1], [np.inf], [np.nan]]:
            with self.assertRaises(ValueError):
                normalized(invalid)
        with self.assertRaises(ValueError):
            blend([1, 2], 5)
        for vector in [[1], [0, 0], [7, 7, 7], [0, 1, 0], [1, 9], [9, 1], [2**64 - 1, 2**64 - 2]]:
            for k in range(5):
                p = blend(vector, k)
                np.testing.assert_allclose(p, blend([x * 100 for x in vector], k))
                self.assertAlmostEqual(sum(p), 1)
            np.testing.assert_allclose(blend(vector, 0), np.full(len(vector), 1 / len(vector)))
            np.testing.assert_allclose(blend(vector, 4), normalized(vector))
        a = np.array([1.0, 9.0])
        b = a[::-1]
        self.assertEqual(a.sum(), b.sum())
        np.testing.assert_allclose(blend(a, 4), [0.1, 0.9])
        self.assertAlmostEqual(0.5 * np.abs(blend(a, 4) - blend(b, 4)).sum(), 0.8)

    def test_future_pass_two_fields_cannot_affect_first_span(self):
        before = data([1, 9, 0, 7, 4])
        after = [
            r | {"label": 1000}
            if i < 2
            else r | {"label": 3000, "complexity": 900, "match": 0, "group": 2}
            for i, r in enumerate(before)
        ]
        a, b = Stream(before), Stream(after)
        for rule in RULES:
            p = a.allocate(rule)
            np.testing.assert_allclose(p[:2], b.allocate(rule)[:2])
            self.assertAlmostEqual(p.sum(), 1)
            self.assertTrue(np.all(p >= 0))

    def test_short_groups_and_sparse_fallback(self):
        with self.assertRaises(ValueError):
            spans(np.array([0, 1, 0]))
        for source, rule in itertools.product(([0], [7, 0, 0], [0, 0, 0], [0, 0, 1]), RULES):
            s = Stream(data(source))
            p = s.allocate(rule)
            self.assertAlmostEqual(p.sum(), 1)
            self.assertTrue(0 <= s.scores(p)["tv_plan"] <= 1)
        with self.assertRaises(ValueError):
            choose({(RULES[0], "x"): 1, (RULES[0], "y"): 1}, {(RULES[0], "x"): 1})
