# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from reconcile import blend, replay

EXAMPLE = """title frames=3 bits=3000 mass=2 floor=0 excess=0
admit next=0 count=2 forecast=3 committed=0 active=0 available=3000 minimum=0 missing=0
bill index=Some(0) released=1500 bits=600 committed=600 active=1500 available=900 overdraw=0
admit next=2 count=1 forecast=1 committed=600 active=1500 available=900 minimum=0 missing=0
bill index=Some(1) released=1500 bits=2304 committed=2904 active=900 available=0 overdraw=804
bill index=None released=0 bits=40 committed=2944 active=900 available=0 overdraw=844
bill index=Some(2) released=900 bits=40 committed=2984 active=0 available=16 overdraw=0
settle committed=2984 packets=2984 active=0 remaining=0 overdraw=0
"""


class TestReplay(unittest.TestCase):
    def test_blend(self):
        for i in range(5):
            mode = str(i)
            self.assertEqual(blend([0, 0], mode), [1, 1])
            self.assertEqual(blend([], mode), [])
            weights = blend([1, 9], mode)
            self.assertEqual(weights, blend([9, 1], mode)[::-1])
            self.assertEqual(weights[0] * 10, sum(weights) * (5 - i))
            wide = blend([0, 2**64 - 1, 1], mode)
            self.assertLess(max(wide), 2**64)
            self.assertEqual(min(wide) == 0, i == 4)
        with self.assertRaises(ValueError):
            blend([1], "5")

    def apply(self, log):
        meta = {
            "fps": "1",
            "target_kbps": 1,
            "keyint": 120,
            "payload_bits": 2984,
            "experiment": {"SPLOT_RND_ALLOC": "book"},
        }
        first = [{"bits": 1}, {"bits": 1}, {"bits": 0}]
        last = [
            {
                "display": 0,
                "kind": "Key",
                "group": 0,
                "grant": 1500,
                "bits": 600,
                "display_bits": 0,
            },
            {
                "display": 1,
                "kind": "Inter",
                "group": 0,
                "grant": 1500,
                "bits": 2304,
                "display_bits": 40,
            },
            {
                "display": 2,
                "kind": "Display",
                "group": 2,
                "grant": 0,
                "bits": 0,
                "display_bits": 40,
            },
        ]
        return replay(meta, first, last, log)

    def test_exact(self):
        outcome = self.apply(EXAMPLE)
        self.assertEqual(outcome["residual"], 16)
        self.assertEqual(outcome["admissions"][1]["active"], 1500)
        self.assertEqual(outcome["admissions"][1]["granted"], 900)

    def test_damage(self):
        for log in (
            EXAMPLE.replace("active=1500", "active=0"),
            EXAMPLE.replace("packets=2984", "packets=2983"),
            EXAMPLE.replace("released=900", "released=0"),
            EXAMPLE + EXAMPLE,
            EXAMPLE.split("settle")[0],
            EXAMPLE.replace("index=Some(0)", "index=Some(1)"),
        ):
            with self.assertRaises(ValueError):
                self.apply(log)
