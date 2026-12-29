# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import unittest

from modes import INTRA, TIP, join


class ModeTrace(unittest.TestCase):
    def setUp(self):
        self.headers = [
            {
                "ivf_frame": {"index": 0},
                "frame_header_core": {"frame_type": "key", "quantization": {"base_q_idx": 22}},
            },
            {
                "ivf_frame": {"index": 1},
                "frame_header_core": {"frame_type": "inter", "quantization": {"base_q_idx": 31}},
            },
            {
                "ivf_frame": {"index": 1},
                "frame_header_core": {
                    "frame_type": "inter",
                    "inter": {"tip_frame_mode": "as_output"},
                },
            },
            {"ivf_frame": {"index": 2}, "frame_header_core": {"show_existing_frame": True}},
        ]
        self.last = [
            {
                "display": 0,
                "kind": "Key",
                "order": 0,
                "packet": 0,
                "q": 22,
                "flags": 0,
                "tip_diff": 0,
            },
            {
                "display": 1,
                "kind": "Inter",
                "order": 2,
                "packet": 1,
                "q": 21,
                "flags": TIP,
                "tip_diff": 1,
            },
            {
                "display": 2,
                "kind": "Inter",
                "order": 1,
                "packet": 1,
                "q": 31,
                "flags": 16,
                "tip_diff": 0,
            },
        ]
        self.first = [{**r, "flags": 0, "tip_diff": 0} for r in self.last]

    def evaluate(self):
        return join(self.headers, self.first, self.last)

    def test_committed_versus_signaled_and_reordered(self):
        result = self.evaluate()
        self.assertEqual(
            (result["coded"], result["quantized"], result["qmin"], result["qmax"]), (3, 2, 22, 31)
        )
        self.assertEqual(result["tip_positions"], [1])
        self.assertEqual(result["tip_diff"], 1)
        self.assertEqual(result["probe_count"], 0)

    def test_legacy_is_not_zero(self):
        for r in self.first + self.last:
            del r["tip_diff"]
            r["flags"] = 0
        result = self.evaluate()
        self.assertEqual(result["tip_positions"], [1])
        self.assertIsNone(result["tip_diff"])
        self.assertIsNone(result["probe_count"])

    def test_intra_refresh_requires_both_observation_fields(self):
        self.headers[1]["frame_header_core"]["frame_type"] = "intra_only"
        with self.assertRaisesRegex(ValueError, "type differs"):
            self.evaluate()
        self.last[2]["flags"] |= INTRA
        self.assertEqual(self.evaluate()["quantized"], 2)
        self.last[2]["kind"] = "Key"
        with self.assertRaisesRegex(ValueError, "type differs"):
            self.evaluate()

    def test_intra_only_may_not_be_a_tip_output(self):
        self.headers[2]["frame_header_core"]["frame_type"] = "intra_only"
        self.last[1]["flags"] |= INTRA
        with self.assertRaisesRegex(ValueError, "TIP"):
            self.evaluate()

    def test_no_lost_tip_flags(self):
        self.last[1]["flags"] = 0
        self.last[1]["tip_diff"] = 0
        with self.assertRaisesRegex(ValueError, "incorrect committed"):
            self.evaluate()

    def test_wrong_signal_or_packet(self):
        for key in ["q", "packet", "order", "tip_diff"]:
            with self.subTest(key=key):
                self.last[0][key] += 1
                with self.assertRaises(ValueError):
                    self.evaluate()
                self.last[0][key] -= 1
        self.headers[2]["frame_header_core"]["quantization"] = {"base_q_idx": 21}
        with self.assertRaises(ValueError):
            self.evaluate()
