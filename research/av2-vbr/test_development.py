# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import unittest
from pathlib import Path
from unittest.mock import patch

import long_inputs
import onset


class DevelopmentTests(unittest.TestCase):
    def test_onset_retains_every_position_after_start(self):
        for n in onset.ONSET:
            order = onset.indices(n)
            self.assertEqual(len(order), 96)
            self.assertEqual(order[:n], [0] * n)
            self.assertEqual(order[n:], list(range(n, 96)))
        for n in (-1, 0, 3, 97):
            with self.assertRaises(ValueError):
                onset.indices(n)

    def test_long_inputs_check_both_stream_and_sample_identity(self):
        def read(path, raw):
            n, _, sha = long_inputs.SOURCES[path.stem]
            self.assertTrue(raw)
            return {
                "width": 176,
                "height": 144,
                "depth": 8,
                "frames": n,
                "fps": "30000/1001",
                "chroma": "420",
                "full_range": False,
                "raw_sha256": sha,
            }

        with patch.object(long_inputs, "verify_input") as verify:
            with patch.object(long_inputs, "y4m", side_effect=read):
                rows = long_inputs.verify(Path("dev"))
            self.assertEqual([r["frames"] for r in rows], [2000, 2001, 2101])
            for row in rows:
                self.assertEqual(row["split"], "dev")
                verify.assert_any_call(
                    Path("dev", row["name"] + ".y4m"), row["input_sha256"]
                )
            for key, wrong in [("raw_sha256", "0" * 64), ("fps", "30"), ("frames", 0)]:
                bad = dict(rows[0])
                fields = read(Path("dev/highway_qcif.y4m"), True)
                fields[key] = wrong
                self.assertNotEqual(fields[key], bad[key])
                with (
                    patch.object(long_inputs, "y4m", return_value=fields),
                    self.assertRaisesRegex(ValueError, "wrong video properties"),
                ):
                    long_inputs.verify(Path("dev"))
