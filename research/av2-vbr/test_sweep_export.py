# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import sweep_export as sweep


class Review(unittest.TestCase):
    def test_direct_entry_from_a_clean_process(self):
        subprocess.run(
            [sys.executable, sweep.__file__, "--help"],
            cwd=Path(sweep.__file__).parent,
            stdout=subprocess.DEVNULL,
            check=True,
        )

    def test_exclusion_does_not_make_an_operating_point(self):
        with TemporaryDirectory() as work:
            folder = Path(work)
            score = {
                "input_sha256": "a",
                "ivf_sha256": "b",
                "temporal_exclusion": "non-finite display-frame quality",
                "xpsnr_y": 42,
            }
            (folder / "scored.json").write_text(json.dumps(score))
            (folder / "scores.stdout").write_text("kind,xpsnr_y\nframe,inf\nframe,0\nvideo,42\n")
            job = {"input_sha256": "a", "frames": 2}
            row = sweep.blocked(folder, job, "saturated")
            self.assertEqual(row["nonfinite_y"], 1)
            self.assertNotIn("xpsnr_y", row)
            self.assertEqual(row["error"], "saturated")
            for bad in (dict(job, input_sha256="b"), dict(job, frames=1)):
                with self.assertRaises(ValueError):
                    sweep.blocked(folder, bad, "saturated")

    def test_modified_or_promoted_costs(self):
        with TemporaryDirectory() as work:
            folder = Path(work)
            (folder / "checkpoint.json").write_text('{"rows":{},"failures":{}}')
            expected = {"matched_time": False, "ratio": 1}
            for data in (expected, dict(expected, matched_time=True), dict(expected, ratio=2)):
                (folder / "screen.json").write_text(json.dumps(data))
                with patch.object(sweep.match, "report", return_value=expected):
                    if expected == data:
                        self.assertEqual(sweep.report(folder, {}, {}), expected)
                    else:
                        with self.assertRaises(ValueError):
                            sweep.report(folder, {}, {})
