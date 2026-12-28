# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""No encodes, no external processes, no actual corpus files."""

import contextlib
import hashlib
import io
import json
import struct
import tempfile
import unittest
from dataclasses import replace
from fractions import Fraction
from pathlib import Path
from unittest import mock

import legacy
import legacy_sources as inputs

HEADER = b"YUV4MPEG2 W2 H2 F30000:1001 Ip C420jpeg\n"


def pictures(n=3):
    return HEADER + b"".join(b"FRAME Xk=1\n" + bytes([i]) * 6 for i in range(n))


def records(lengths, declared):
    head = struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"AV02", 2, 2, 30000, 1001, declared, 0)
    return head + b"".join(struct.pack("<IQ", v, i) + b"x" * v for i, v in enumerate(lengths))


def sha(data):
    return hashlib.sha256(data).hexdigest()


class HistoricalCases(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        for target in ("subprocess.Popen", "campaign.point", "campaign.run", "campaign.score"):
            patch = mock.patch(target, side_effect=AssertionError(f"attempted {target}"))
            patch.start()
            self.addCleanup(patch.stop)

    def args(self, *extra):
        return legacy.arguments(
            [
                "--root",
                str(self.root / "work"),
                "--inputs",
                str(self.root),
                "--stock",
                str(self.root),
                *extra,
            ]
        )

    def test_arm_compatibility_and_explicit_experiment(self):
        args = self.args(
            "--arm",
            "guard",
            "--binary",
            "example",
            "--passes",
            "2",
            "--env",
            "SPLOT_RND_OPEN=guard,SPLOT_RND_ALLOC=book",
            "--trace",
        )
        legacy.bind_arm(args, {"encoder": "original"})
        self.assertFalse(args.root.exists())
        args.run = True
        legacy.bind_arm(args, {"encoder": "original"})
        args.run = False
        legacy.bind_arm(args, {"encoder": "original"})
        with self.assertRaises(ValueError):
            legacy.bind_arm(args, {"encoder": "replacement"})
        with legacy.settings(args, self.root):
            self.assertEqual(legacy.os.environ["SPLOT_OBSERVE"], str(self.root / "trace.csv"))
        self.assertNotIn("SPLOT_OBSERVE", legacy.os.environ)
        args.env = {}
        with self.assertRaises(ValueError):
            legacy.bind_arm(args, {"encoder": "original"})

    def test_prepared_generator_reuses_exact_bytes(self):
        small = pictures()
        src = inputs.Source("small.y4m", sha(small), 2, 2, "30000/1001", 8, 3)
        args = self.args()
        with (
            mock.patch.dict(inputs.SOURCES, Scroll=src),
            mock.patch.object(inputs, "scroll", return_value=[small]),
        ):
            needed, files = inputs.inspect("Scroll", args, None, "a")
            self.assertFalse(needed["ready"] or files)
            made, files = inputs.inspect("Scroll", args, None, "a", prepare=True)
            self.assertTrue(made["ready"])
            self.assertEqual(files[3][0].read_bytes(), small)
            with mock.patch.object(inputs, "materialize", side_effect=AssertionError("duplicate")):
                self.assertEqual(inputs.inspect("Scroll", args, None, "a", prepare=True)[1], files)
            files[3][0].write_bytes(b"damaged")
            with self.assertRaises(ValueError):
                inputs.inspect("Scroll", args, None, "a")

    def test_exact_matrix_and_ladders(self):
        a = self.args()
        rows = list(legacy.matrix(a, None))
        self.assertEqual(len(rows), 44)
        self.assertEqual(len({r["id"] for r in rows}), 44)
        self.assertEqual(
            {r["title_id"] for r in rows if r["split"] == "cal"}, {"ParkJoy", "SparksElevator"}
        )
        for r in rows:
            self.assertEqual(r["threads"], 1)
            if r["case"] == "3094":
                self.assertEqual((r["frames"], r["keyint"], r["target_kbps"]), (96, 240, None))
            else:
                self.assertEqual(r["keyint"], 120)
            if r["case"] == "3141":
                self.assertIn(r["frames"], (33, 200))
                self.assertEqual(r["target_kbps"], 2500)
            if r["case"] == "2775":
                self.assertEqual((r["frames"], r["target_kbps"]), (180, 1000))
        a = self.args("--cases", "RedKayak", "--raw-presets", "5,8,10", "--midpoints")
        dense = list(legacy.matrix(a, None))
        self.assertEqual(len(dense), 42)
        self.assertEqual({r["target_kbps"] for r in dense}, {250, 354, 500, 707, 1000, 1414, 2000})
        r = list(legacy.matrix(self.args("--cases", "3094", "--controls"), 37))
        self.assertEqual(
            [(i["mode"], i["target_kbps"]) for i in r], [("vbr", 37), ("vbr", 37), ("cbr", 37)]
        )

    def test_invalid_requests(self):
        for argv in (
            ["--cases", "3199,3199"],
            ["--cases", "unknown"],
            ["--arm", "../outside"],
            ["--binary", "candidate"],
            ["--arm", "x", "--trace"],
            ["--arm", "x", "--env", "PATH=unchecked"],
            ["--run", "--check-only"],
        ):
            with (
                self.subTest(argv=argv),
                contextlib.redirect_stderr(io.StringIO()),
                self.assertRaises(SystemExit),
            ):
                self.args(*argv)

    def test_read_only_missing_and_tampered(self):
        expected = pictures(130)
        src = inputs.Source("wiki.y4m", sha(expected), 2, 2, "30000/1001", 8)
        f = self.root / src.name
        tool = self.root / "tool"
        tool.write_bytes(b"fixture")
        pins = dict.fromkeys(legacy.PIN, sha(tool.read_bytes()))
        with (
            mock.patch.dict(inputs.SOURCES, Wikipedia=src),
            mock.patch.dict(legacy.PIN, pins),
            mock.patch("campaign.tool", return_value=str(tool)),
        ):
            a = self.args("--cases", "3186", "--check-only")
            for data, label in ((None, "missing"), (b"different", "invalid"), (expected, "exact")):
                if data:
                    f.write_bytes(data)
                result = legacy.audit(a)
                self.assertEqual(result["sources"]["Wikipedia"]["status"], label)
                self.assertEqual(bool(result["problems"]), label != "exact")
                self.assertEqual(len(result["points"]), 2)
                self.assertFalse(a.root.exists())
            with mock.patch.dict(inputs.SOURCES, Wikipedia=replace(src, width=4)):
                self.assertEqual(legacy.audit(a)["sources"]["Wikipedia"]["status"], "invalid")

    def test_scroll_motion_boundary_and_crf_rounding(self):
        inputs.verify_scroll()
        chunks = iter(inputs.scroll())
        self.assertIn(b"W320 H240 F30:1", next(chunks))
        for i in range(96):
            self.assertEqual(next(chunks), b"FRAME\n")
            page = next(chunks)
            if not i:
                original = page
            if i <= 48:
                self.assertEqual(page, original)
            if i == 49:
                self.assertEqual(page[: -6 * 320], original[6 * 320 :])
                self.assertNotEqual(page, original)
            self.assertEqual(next(chunks), bytes([128]) * (320 * 240 // 2))
        self.assertEqual(legacy.rounded([1150], "30"), 35)
        self.assertEqual(legacy.rounded([1150], "30000/1001"), 34)
        self.assertEqual(legacy.rounded([1], "30"), 1)

    def test_grouped_input_and_tagged_prefix_cache(self):
        data = records([3, 5], 3)
        f = self.root / "source.ivf"
        f.write_bytes(data)
        full = self.root / "whole.y4m"
        full.write_bytes(pictures())
        raw = sha(b"".join(bytes([i]) * 6 for i in range(3)))
        src = inputs.Source(
            f.name, sha(data), 2, 2, "30000/1001", 8, 3, raw, ((2, sha(pictures(2))),), 2
        )
        self.assertEqual(inputs.input_records(f, src), {"records": 2, "declared": 3, "displays": 3})
        inputs.validate_y4m(full, src, 3, raw=True)
        with self.assertRaises(ValueError):
            inputs.validate_y4m(full, replace(src, raw_sha="0" * 64), 3, raw=True)
        with self.assertRaises(ValueError):
            inputs.input_records(f, replace(src, records=3))
        args = self.args()
        with mock.patch.dict(inputs.SOURCES, Johnny=src):
            status, files = inputs.inspect("Johnny", args, None, "a")
            self.assertFalse(status["ready"])
            self.assertEqual(files, {})
            cache = args.root / "_inputs/Johnny"
            cache.mkdir(parents=True)
            out = cache / "2.y4m"
            digest = inputs.prefix(full, out, src, 2)
            self.assertEqual(out.read_bytes(), pictures(2))
            (cache / "source.json").write_text(
                json.dumps(inputs.identity(src, "a") | {"hashes": {"2": digest}})
            )
            self.assertEqual(inputs.inspect("Johnny", args, None, "a")[1][2], (out, digest))
            with self.assertRaises(ValueError):
                inputs.inspect("Johnny", args, None, "b")
            out.write_bytes(pictures(1))
            with self.assertRaises(ValueError):
                inputs.inspect("Johnny", args, None, "a")
            (cache / "source.json").write_text(
                json.dumps(inputs.identity(src, "a") | {"hashes": {"2": sha(pictures(1))}})
            )
            with self.assertRaises(ValueError):
                inputs.inspect("Johnny", args, None, "a")
        for bad in (b"", data[:36], data[:-1], records([3, 5], 17)):
            f.write_bytes(bad)
            with self.assertRaises(ValueError):
                inputs.input_records(f, src)

    def test_two_coded_rows_three_displays_and_stale_receipt(self):
        out = self.root / "out.ivf"
        source = self.root / "source.y4m"
        source.write_bytes(pictures())
        out.write_bytes(records([300, 100, 5], 3))
        bits = [2400, 800, 40]
        params = {"engine": "splot", "source": str(source), "frames": 3, "passes": 2, "audit": True}
        row = params | legacy.campaign.y4m(source)
        row.update(legacy.measure.rate_metrics(bits, Fraction(row["fps"]), 1))
        row.update(
            mode="cbr",
            target_kbps=1,
            immediate=3,
            implicit=0,
            raw_sha256="fixture",
            exe_sha256="a",
            ivf_sha256=sha(out.read_bytes()),
            scorer_sha256=legacy.PIN["splot"],
            avmdec_sha256=legacy.PIN["avmdec"],
            frame_score_sha256=legacy.PIN["frame_score"],
        )
        (self.root / "packets.json").write_text(json.dumps({"bits": bits, "pts": [0, 1, 2]}))
        (self.root / "encode1.stderr").write_text("pass 1/2\npass 2/2\n")
        for name in ("encode1", "inspect", "validate", "reference", "decode", "scores"):
            (self.root / f"{name}.json").write_text('{"exit":0}')
        (self.root / "encode1.stdout").write_text(
            "frame,pts,qp,bits,psnr_y\n0,0,90,2400,40\n1,2,1,800,inf\n"
        )
        (self.root / "scores.stdout").write_text(
            "kind,index,psnr_y,xpsnr_y\nframe,0,30,31\nframe,1,28,30\nframe,2,32,33\nvideo,3,30,31\n"
        )
        self.assertEqual(legacy.check_receipt(self.root, row, params, "a"), bits)
        info = legacy.diagnostics(self.root, row, bits)
        self.assertEqual(info["coded_bits"], 3200)
        self.assertEqual(info["payload_minus_coded"], 40)
        self.assertEqual(info["q1_pts"], [2])
        self.assertEqual(info["coded_psnr_y_cap60"], 50)
        self.assertEqual(info["underflows"], [0, 1, 2])
        self.assertAlmostEqual(info["coded_kbps"], 32000 / 1001)
        for override in ({"exe_sha256": "b"}, {"ivf_sha256": "bad"}, {"actual_kbps": 100}):
            with self.assertRaises(ValueError):
                legacy.check_receipt(self.root, row | override, params, "a")
        (self.root / "encode1.stderr").write_text("one pass")
        with self.assertRaises(ValueError):
            legacy.check_receipt(self.root, row, params, "a")


if __name__ == "__main__":
    unittest.main()
