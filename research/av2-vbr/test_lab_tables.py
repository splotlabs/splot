# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import lab_tables as tables


class ExportTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "pair.json").write_text("{}")
        self.blocked = {
            "names": ["stock", "fast"],
            "blocked": "no clean batch",
            "attempts": [
                {"faults": ["A/A noise"], "gaps": [], "aa": {"aa_noise": 0.04}} for _ in range(3)
            ],
        }

    def test_bad_aa_cannot_supply_a_speed_claim(self):
        row = tables.summary("test", self.root, self.blocked)
        self.assertEqual(row["status"], "blocked")
        self.assertIsNone(row["paired_wall_s"])
        self.assertEqual(row["aa_noise"], [0.04] * 3)
        self.blocked["matched_time"] = True
        with self.assertRaises(ValueError):
            tables.summary("test", self.root, self.blocked)

    def test_keep_first_failed_attempt_and_incomplete_data(self):
        self.blocked["attempts"][0] = {"faults": ["thermal"], "gaps": ["missing power"]}
        row = tables.summary("test", self.root, self.blocked)
        self.assertEqual(row["aa_noise"][0], "incomplete")
        self.assertEqual(row["gaps"], ["missing power"])
        with self.assertRaisesRegex(ValueError, "missing trial"):
            tables.receipts("test", self.root, self.blocked)

    def test_distinct_studies_and_immutable_output(self):
        duplicate = self.root / "folder"
        with self.assertRaisesRegex(ValueError, "distinct studies"):
            tables.export([duplicate, duplicate], self.root, None, "score")
        prefix = self.root / "two"
        with patch.object(tables, "collect", return_value={"points": [{"arm": "off"}]}):
            prefix.with_suffix(".points.csv").write_text("unchanged")
            with self.assertRaisesRegex(ValueError, "preexisting"):
                tables.export([duplicate], prefix, None, "score")
        self.assertEqual(prefix.with_suffix(".points.csv").read_text(), "unchanged")


if __name__ == "__main__":
    unittest.main()
