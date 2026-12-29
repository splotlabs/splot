# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from ledger_oracle import CAP, allocate
from reconcile import blend, repay, replay, terminal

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
    def test_terminal_closed_key(self):
        weights = [40, 0, 0, 0, 90]
        rows = [
            {
                "display": i,
                "kind": "Key" if i % 4 == 0 else "Inter",
                "flags": 512 if i % 4 == 0 else 0,
                "bits": w,
                "pts": 100,
            }
            for i, w in enumerate(weights)
        ]
        for rule, answer in (("linear", 30), ("root", 50)):
            trial = {"SPLOT_RND_END_KEY": rule}
            receipt = f"terminal-key at=4 weight={answer}"
            self.assertEqual(terminal(rows, trial, receipt), weights[:-1] + [answer])
            self.assertEqual(weights, [r["bits"] for r in rows])
            for corrupt in ("", "terminal-key unchanged", receipt + "0", receipt + "\n" + receipt):
                with self.assertRaises(ValueError):
                    terminal(rows, trial, corrupt)
            with self.assertRaises(ValueError):
                terminal(rows[::-1], trial, receipt)
            with self.assertRaises(ValueError):
                terminal(rows, {}, receipt)
            for at in (0, -1):
                changed = rows.copy()
                changed[at] = dict(rows[at], flags=0)
                self.assertEqual(terminal(changed, trial, "terminal-key unchanged"), weights)

    def test_terminal_excess(self):
        rule = {"SPLOT_RND_END_KEY": "linear"}
        for weight, change in [(0, 0), (10, 0), (20, 0), (22, 1)]:
            bits = [10, 10, 10, 10, weight, 0]
            rows = [
                {
                    "display": i,
                    "kind": "Key" if i % 4 == 0 else "Inter",
                    "flags": 512 if i % 4 == 0 else 0,
                    "bits": w,
                }
                for i, w in enumerate(bits)
            ]
            expected = "terminal-key at=4 weight=21" if change else "terminal-key unchanged"
            self.assertEqual(terminal(rows, rule, expected), bits[:4] + [weight - change, 0])

    def test_short_horizon(self):
        w = [1] * 7
        floor = [0] * 7
        self.assertEqual(list(repay(775000, w, floor, [125000] * 7, 2))[:2], [75000, 100000])
        self.assertEqual(list(repay(975000, w, floor, [125000] * 7, 2))[:2], [175000, 150000])
        for w in ([1, 9, 0, 0], [0] * 4, [1, 1, 1, 1], [9, 0, 1, 1]):
            for f in ([0] * 4, [40, 200, 40, 40]):
                nominal = list(allocate(4000, w, f))
                for cash in (0, 3, 300, 2048, 4096, CAP + 1, 4 * CAP + 1):
                    for horizon in (1, 2, 4, 8):
                        grants = list(repay(cash, w, f, nominal, horizon))
                        self.assertEqual(sum(grants), min(cash, 4 * CAP))
                        self.assertTrue(all(0 <= g <= CAP for g in grants))
                        if cash >= sum(f):
                            self.assertTrue(all(g >= m for g, m in zip(grants, f, strict=True)))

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
