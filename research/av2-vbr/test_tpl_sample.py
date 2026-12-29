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
                "q": 96,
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
        self.headers = [
            {
                "ivf_frame": {"index": i},
                "frame_header_core": {"frame_type": kind, "quantization": {"base_q_idx": 96}},
            }
            for i, kind in enumerate(("key", "inter", "key"))
        ]

    def test_committed_only(self):
        result = inspect(self.row, self.trials, self.packets, self.headers)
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
                inspect(self.row, trials, self.packets, self.headers)

    def test_shifted_packet_charge_with_same_total(self):
        with self.assertRaisesRegex(ValueError, "display-only"):
            inspect(self.row, self.trials, [136, 72, 144], self.headers)

    def test_hidden_and_display_only(self):
        self.trials[2]["packet"] = 0
        self.headers[1]["ivf_frame"]["index"] = 0
        self.row.update(show_existing=1, payload_bits=392)
        report = inspect(self.row, self.trials, [208, 40, 144], self.headers)
        self.assertEqual(report["display_bits"], 40)

    def test_missing_forced_key(self):
        self.row["force"] = 1
        with self.assertRaisesRegex(ValueError, "bitstream"):
            inspect(self.row, self.trials, self.packets, self.headers)

    def test_intra_only_is_priced_as_intra_and_does_not_reset_references(self):
        self.trials[2].update(key=1, offset=-3)
        self.headers[1]["frame_header_core"]["frame_type"] = "intra_only"
        result = inspect(self.row, self.trials, self.packets, self.headers)
        self.assertEqual(result["intra_only"], [1])
        self.assertEqual(self.trials[2]["signaled"], "intra_only")
        self.row["force"] = 1
        with self.assertRaisesRegex(ValueError, "bitstream"):
            inspect(self.row, self.trials, self.packets, self.headers)

    def test_tip_is_distinct_from_missing_quantizer(self):
        c = self.headers[1]["frame_header_core"]
        c.pop("quantization")
        with self.assertRaisesRegex(ValueError, "signaled qindex"):
            inspect(self.row, self.trials, self.packets, self.headers)
        c["inter"] = {"tip_frame_mode": "as_output"}
        report = inspect(self.row, self.trials, self.packets, self.headers)
        self.assertEqual(report["tip"], [1])
        self.assertEqual(self.trials[2]["signaled"], "tip")
