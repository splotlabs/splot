# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""A direct sample selects repeats and cannot certify matching."""

import unittest

import paired_av2 as paired


class RepeatTests(unittest.TestCase):
    def setUp(self):
        same = dict.fromkeys(paired.native.KEYS, 1)
        same.update(
            keys=[0],
            timing="direct-single",
            frames=96,
            keyint=120,
            passes=2,
            target_kbps=96,
            actual_kbps=95,
            wall_s=1,
            cpu_s=1,
            peak_kib=100,
            xpsnr_y=32,
            xpsnr_611=32,
            worst_s_y=30,
        )
        self.scores = {"a": dict(same, engine="svt"), "b": dict(same, engine="splot")}
        self.pairs = [["a", "b"]]

    def test_selects_both_clocks_and_keeps_anchor_direction(self):
        self.assertEqual(paired.choose(self.pairs, self.scores), self.pairs)
        for key in ("wall_s", "cpu_s"):
            for value in (0.9499, 1.0501):
                trial = self.scores | {"b": self.scores["b"] | {key: value}}
                self.assertEqual(paired.choose(self.pairs, trial), [])
        with self.assertRaises(ValueError):
            paired.choose([["b", "a"]], self.scores)

    def test_rejects_mismatched_comparisons(self):
        for key, value in (
            ("passes", 1),
            ("threads", 2),
            ("keys", [0, 10]),
            ("depth", 10),
            ("saturated", True),
            ("target_kbps", 95),
        ):
            trial = self.scores | {"b": self.scores["b"] | {key: value}}
            with self.subTest(key=key), self.assertRaises(ValueError):
                paired.choose(self.pairs, trial)

    def test_blocked_has_no_paired_costs_even_after_partial_batch(self):
        rejected = {"faults": ["drift"], "ab": {"median_ratio": {"cpu_s": 0.97}}}
        summary = paired.reduce_pair(
            self.pairs[0],
            {"attempts": [rejected] * 3, "blocked": "no clean batch", "gaps": []},
        )
        self.assertEqual(summary["status"], "blocked")
        self.assertIsNone(summary["paired_cpu_s"])
        self.assertEqual(summary["batches"], 3)
