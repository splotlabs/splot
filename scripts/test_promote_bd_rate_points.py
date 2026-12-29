# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import promote_bd_rate_points as promo


def make_zip(entries: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for name, data in entries.items():
            archive.writestr(name, data)
    return buf.getvalue()


SAMPLE_ROW = (
    "crf-p10,Johnny-720p,base,28,130,60,1,1000,8000,369.23,,,42.0,42.5,41.0,41.5"
)
SAMPLE_CSV = f"{promo.CSV_HEADER}\n{SAMPLE_ROW}\n"


class PromoteBdRatePointsTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.output = self.root / "target/bd-rate/base-points.csv"
        self.xtask = self.root / "xtask-bin"

    def test_rejects_protected_file_changes(self):
        with patch.object(promo, "changed_files", return_value={"xtask/src/bd_rate.rs"}):
            ok, reason = promo.promote(
                repo_root=self.root,
                repo="splotlabs/splot",
                sha="a" * 40,
                head_sha256="b" * 64,
                bd_hash="c" * 64,
                xtask=self.xtask,
                output=self.output,
            )
        self.assertFalse(ok)
        self.assertIn("xtask/src/bd_rate.rs", reason)
        self.assertFalse(self.output.exists())

    def test_rejects_fork_pr(self):
        fork_pr = [
            {
                "number": 99,
                "merge_commit_sha": "a" * 40,
                "head": {"sha": "d" * 40, "repo": {"full_name": "attacker/splot"}},
            }
        ]
        with patch.object(promo, "run_cmd", return_value=json.dumps(fork_pr).encode()):
            self.assertIsNone(promo.find_merged_same_repo_pr("splotlabs/splot", "a" * 40))

    def test_extract_rejects_unexpected_zip_entries(self):
        bad_zip = make_zip({"../evil.csv": b"bad"})
        with self.assertRaises(ValueError):
            promo.extract_base_points_csv(bad_zip)
        multi_zip = make_zip({"base-points.csv": SAMPLE_CSV.encode(), "extra": b"x"})
        with self.assertRaises(ValueError):
            promo.extract_base_points_csv(multi_zip)

    def test_validate_rejects_non_base_side_and_bad_header(self):
        bad_side = f"{promo.CSV_HEADER}\n{SAMPLE_ROW.replace(',base,', ',head,')}\n"
        with self.assertRaises(ValueError):
            promo.validate_base_points_csv(bad_side, self.root, self.xtask)
        with self.assertRaises(ValueError):
            promo.validate_base_points_csv("wrong,header\n" + SAMPLE_ROW + "\n", self.root, self.xtask)

    def test_validate_passes_combined_base_and_head_to_xtask(self):
        seen = {}

        def fake_run(args, *, cwd=None, env=None):
            points_dir = Path(args[args.index("--points") + 1])
            seen["csv"] = (points_dir / "points.csv").read_text(encoding="utf-8")
            seen["summary_unset"] = "GITHUB_STEP_SUMMARY" not in env
            return b""

        with patch.dict("os.environ", {"GITHUB_STEP_SUMMARY": "/tmp/summary"}):
            with patch.object(promo, "run_cmd", side_effect=fake_run):
                promo.validate_base_points_csv(SAMPLE_CSV, self.root, self.xtask)

        self.assertTrue(seen["summary_unset"])
        lines = seen["csv"].splitlines()
        self.assertEqual(len(lines), 3)
        self.assertEqual(lines[1].split(",")[2], "base")
        self.assertEqual(lines[2].split(",")[2], "head")

    def test_promote_happy_path_writes_output(self):
        pr = {
            "number": 3328,
            "merge_commit_sha": "a" * 40,
            "head": {"sha": "d" * 40, "repo": {"full_name": "splotlabs/splot"}},
        }
        zip_bytes = make_zip({"base-points.csv": SAMPLE_CSV.encode()})
        with (
            patch.object(promo, "changed_files", return_value={"crates/splot-encode/src/lib.rs"}),
            patch.object(promo, "find_merged_same_repo_pr", return_value=pr),
            patch.object(promo, "find_artifact_id", return_value=4242),
            patch.object(promo, "run_cmd", return_value=zip_bytes),
            patch.object(promo, "validate_base_points_csv"),
        ):
            ok, reason = promo.promote(
                repo_root=self.root,
                repo="splotlabs/splot",
                sha="a" * 40,
                head_sha256="b" * 64,
                bd_hash="c" * 64,
                xtask=self.xtask,
                output=self.output,
            )
        self.assertTrue(ok)
        self.assertIn("PR #3328", reason)
        self.assertEqual(self.output.read_text(encoding="utf-8"), SAMPLE_CSV)


if __name__ == "__main__":
    unittest.main()
