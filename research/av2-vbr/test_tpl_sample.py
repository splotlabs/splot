# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import unittest

from tpl_sample import inspect


class Probe(unittest.TestCase):
    def setUp(self):
        self.row = {
            "frames": 3,
            "force": 2,
            "coded": 3,
            "keys": [0, 2],
            "payload_bits": 352,
            "policy": "neutral",
            "show_existing": 0,
        }

        def item(i, order, key, bits, packet, attempt=0):
            return {
                "display": i,
                "order": order,
                "key": key,
                "bits": bits,
                "packet": packet,
                "committed": int(packet is not None),
                "attempt": attempt,
                "sb_q": 100,
                "lambda_q16": 88,
                "offset": -42 if key else 0,
            }

        self.trials = [
            item(0, 0, 1, 152, None),
            item(0, 0, 1, 128, 0, 1),
            item(1, 1, 0, 80, 1),
            item(2, 2, 1, 144, 2),
        ]
        self.packets = [128, 80, 144]

    def test_committed_only(self):
        result = inspect(self.row, self.trials, self.packets)
        self.assertEqual(result["retries"], 1)
        self.assertEqual(result["rejected_bits"], 152)
        self.assertEqual(result["sampled"], 3)
        self.assertEqual(result["offsets"], [0])

    def test_bad_trace(self):
        for i, k, v in [
            (0, "packet", 0),
            (1, "attempt", 0),
            (1, "lambda_q16", 0),
            (2, "offset", 3),
            (2, "order", 0),
            (3, "key", 0),
            (3, "sb_q", None),
        ]:
            trials = self.trials.copy()
            trials[i] = dict(trials[i], **{k: v})
            with self.subTest(field=k), self.assertRaises(ValueError):
                inspect(self.row, trials, self.packets)

    def test_shifted_packet_charge_with_same_total(self):
        with self.assertRaisesRegex(ValueError, "display-only"):
            inspect(self.row, self.trials, [136, 72, 144])

    def test_hidden_and_display_only(self):
        self.trials[2]["packet"] = 0
        self.row.update(show_existing=1, payload_bits=392)
        report = inspect(self.row, self.trials, [208, 40, 144])
        self.assertEqual(report["display_bits"], 40)

    def test_missing_forced_key(self):
        self.row["force"] = 1
        with self.assertRaisesRegex(ValueError, "bitstream"):
            inspect(self.row, self.trials, self.packets)
