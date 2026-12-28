# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Prove the development guards distinguish expected faults from fresh failures."""

import struct
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import sanity


class SmokeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def stream(self, sizes):
        path = self.root / "out.ivf"
        meta = {"width": 192, "height": 128, "frames": 96, "fps": "30"}
        with path.open("wb") as file:
            file.write(
                struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"AV02", 192, 128, 30, 1, 96, 0)
            )
            for i, size in enumerate(sizes):
                file.write(struct.pack("<IQ", size, i))
                file.write(bytes(size))
        return sanity.payload(path, meta, 96)

    def test_consumed_early_despite_accurate_total(self):
        steady = self.stream([400] * 96)
        early = self.stream([1600] * 24 + [1] * 72)
        self.assertEqual(steady["exhausts_at"], 96)
        self.assertEqual(early["exhausts_at"], 24)
        self.assertLess(early["abs_error_pct"], 1)
        stock = {
            "tile-explicit-1": steady,
            "moving-natural-1": steady,
            "moving-screen-1": steady,
            "zoom10-auto-1": steady,
            "moving-auto-1": {"exhausts_at": 22},
            "moving-auto-2": {"exhausts_at": 22},
        }
        candidate = stock.copy()
        candidate["moving-auto-2"] = steady
        rows = {"stock": stock, "candidate": candidate}
        self.assertEqual(sanity.review(rows), [])
        candidate["moving-auto-2"] = early
        self.assertIn("packet 24", sanity.review(rows)[0])
        candidate["zoom10-auto-1"] = early
        self.assertIn("changed one-pass", sanity.review(rows)[0])

    def test_only_exact_old_tile_failure_allowed(self):
        message = "tiles beyond the frame edge"
        for index, (code, error, partial) in enumerate(
            ((2, message, False), (1, message, False), (2, "other", False), (2, message, True))
        ):

            def runner(cmd, folder, *args, code=code, error=error, partial=partial):
                self.assertIn("--two-pass", cmd)
                self.assertIn("1,3", cmd)
                sanity.campaign.write_json(folder / "encode.json", {"exit": code})
                (folder / "encode.stderr").write_text(error)
                if partial:
                    (folder / "out.ivf").write_bytes(b"partial")
                raise ValueError("simulated failure")

            args = (
                self.root / str(index),
                "probe",
                "decoder",
                "input",
                "tile",
                "explicit",
                2,
                1,
                [],
                True,
            )
            with patch.object(sanity.campaign, "run", side_effect=runner):
                if index:
                    with self.assertRaisesRegex(ValueError, "simulated failure"):
                        sanity.check_one(*args)
                else:
                    self.assertTrue(sanity.check_one(*args)["expected_stock_rejection"])
