# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import copy
import unittest

import attempts as rec
import retry_probe


def row(coding, display, attempt, bits, packet="", offset=""):
    return {
        "coding": coding,
        "display": display,
        "attempt": attempt,
        "q": 100,
        "bits": bits,
        "packet": packet,
        "offset": offset,
    }


class AttemptTests(unittest.TestCase):
    def setUp(self):
        self.rows = [
            row(0, 0, 0, 80, 0, 0),
            row(1, 2, 0, 88),
            row(1, 2, 1, 24, 1, 0),
            row(2, 1, 0, 48, 1, 3),
        ]
        self.info = {"frames": 3, "coded": 3, "show_existing": 1, "payload_bits": 192, "depth": 8}

    def replay(self, rows):
        return rec.counters(rows, [80, 72, 40], self.info)

    def test_does_not_bill_rejected_attempt(self):
        self.assertEqual(
            self.replay(self.rows),
            {"retries": 1, "max_retries": 1, "discarded_bits": 88, "display_bits": 40},
        )

    def test_counter_rejects_repeated_missing_and_orphan_events(self):
        for index, changes in (
            (0, {"coding": 1}),
            (0, {"display": 3}),
            (2, {"attempt": 0}),
            (1, {"display": 1}),
            (3, {"display": 2}),
            (1, {"offset": 0}),
            (2, {"bits": 1}),
            (2, {"q": 256}),
            (3, {"packet": 3}),
            (3, {"offset": 1}),
            (3, {"bits": 56}),
            (3, {"packet": "", "offset": ""}),
        ):
            with self.subTest(changes=changes):
                copy_rows = copy.deepcopy(self.rows)
                copy_rows[index].update(changes)
                with self.assertRaises(ValueError):
                    self.replay(copy_rows)
        with self.assertRaises(ValueError):
            self.replay(self.rows[:-1])
        self.info["show_existing"] = 2
        with self.assertRaises(ValueError):
            self.replay(self.rows)

    def test_unmatched_probe_markers(self):
        a, b = "    let mut frames_read = 0u64;", "    let mut output = match writer {"
        for text in (a, b, b + a, a + a + b, a + b + b):
            with self.assertRaises(ValueError):
                retry_probe.modified(text)
        result = retry_probe.modified(a + b)
        self.assertLess(result.index("start_decision_trace"), result.index(a))
        self.assertLess(result.index("take_decision_trace"), result.index(b))


if __name__ == "__main__":
    unittest.main()
