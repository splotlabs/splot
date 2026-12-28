# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import csv
import hashlib
import json
import math
import struct
import tempfile
import unittest
from pathlib import Path

from compare_temporal import (
    bracket,
    compare,
    comparisons,
    conflicts,
    export,
    match,
    options,
    shared_knots,
    window_rows,
)
from timeline import ordered, rates_and_windows


def point(qs, bits=None, retries=None, **extra):
    n = len(qs)
    meta = {
        "id": "point",
        "title_id": "test",
        "source": "test",
        "split": "dev",
        "input_sha256": "b" * 64,
        "width": 64,
        "height": 64,
        "depth": 8,
        "frames": n,
        "fps": "2",
        "chroma": "420",
        "full_range": False,
        "keyint": 120,
        "keys": [0],
        "threads": 1,
        "content": "auto",
        "scorer_sha256": "c" * 64,
        "target_kbps": 1,
        "xpsnr_y": qs[0],
    }
    meta.update(extra)
    sizes = bits or [256] * n
    return rates_and_windows(meta, qs, sizes, list(range(len(sizes))), retries)


def ladder(multiplier):
    return {
        2**i: point([31 + i] * 4, [multiplier * 2**i] * 4, target_kbps=2**i, id=f"point{i}")
        for i in range(4)
    }


class Temporal(unittest.TestCase):
    def test_fractional_whole_and_sliding(self):
        for fps, n in [("30000/1001", 30), ("60000/1001", 60), ("25", 25)]:
            p = point([38] + [29] * n + [40], fps=fps)
            self.assertEqual(p.meta["worst_at"], 1)
            self.assertEqual(p.meta["window_frames"], n)
            self.assertEqual(len(p.windows), 3)
            self.assertAlmostEqual(p.windows[-1], 29 + 11 / n)
        q = point([14, 18], fps="30000/1001")
        self.assertEqual(q.windows, [16])
        self.assertEqual(q.meta["last_window_bits"], 512)
        self.assertEqual(q.meta["target_bits"], "1001/15")
        self.assertEqual(point([14]).meta["p95_jump_y"], 0)

    def test_final_window_split_at_actual_key(self):
        p = point([40, 41, 23, 19, 33, 34], [100, 200, 30, 40, 200, 100], keys=[0, 4], fps="4")
        self.assertEqual(p.meta["pre_key_y"], 21)
        self.assertEqual(p.meta["pre_key_bits"], 70)
        self.assertEqual(p.meta["key_y"], 33)
        self.assertEqual(p.meta["key_bits"], 200)
        self.assertEqual(p.meta["post_key_y"], 34)
        self.assertEqual(p.meta["post_key_bits"], 100)
        self.assertEqual(p.meta["last_window_bits"], 370)

    def test_packet_order_and_budget(self):
        p = point([30] * 4, [1000, 1000, 8, 8])
        self.assertEqual(p.meta["target_bits"], "2000")
        self.assertEqual(p.meta["first_over_packet_count"], 3)
        self.assertEqual(p.meta["error_bits"], 16)
        self.assertEqual((p.meta["frontload_frames"], p.meta["frontload_pct"]), (2, 50))
        self.assertEqual(p.meta["last_window_bits"], 16)
        q = point([35] * 4, [1200, 1600])
        self.assertIsNone(q.cumulative)
        self.assertNotIn("last_window_bits", q.meta)
        self.assertEqual(q.meta["actual_kbps"], 1.4)
        self.assertEqual(q.meta["first_over_packet_count"], 2)
        with self.assertRaisesRegex(ValueError, "inconsistent payload"):
            point([30, 31], payload_bits=4000)

    def test_order_and_coverage(self):
        rows = [{"pts": 2, "xpsnr_y": 30}, {"pts": 0, "xpsnr_y": 35}, {"pts": 1, "xpsnr_y": 33}]
        self.assertEqual(ordered(rows, 3, "pts"), [35, 33, 30])
        with self.assertRaisesRegex(ValueError, "display order"):
            ordered(rows[0:1] * 3, 3, "pts")
        with self.assertRaisesRegex(ValueError, "display order"):
            ordered([dict(r, index=r["pts"]) for r in rows], 3, "index")
        a = point([31, 33, 35, 37, 39])
        b = point([31, 33, math.inf, 37, 39])
        row = compare(a, b, "exact")
        self.assertEqual(b.windows, [32, None, None, 38])
        self.assertEqual(row["finite_windows"], 2)
        self.assertEqual(row["signals"], "incomplete_windows")
        self.assertNotIn("delta_p95_jump_y", row)
        self.assertEqual(len(list(window_rows(row, a, b))), 4)

    def test_signed_changes_and_local_loss(self):
        a, b = point([30, 30, 36, 36]), point([36, 36, 30, 30])
        row = compare(a, b, "exact")
        self.assertEqual(row["delta_worst_s_y"], 0)
        self.assertEqual(row["min_window_at"], 2)
        self.assertEqual(row["min_window_delta_y"], -6)
        self.assertEqual(row["loss_windows"], 1)
        self.assertEqual(row["signals"], "last_s_y")
        self.assertEqual(row["p95_abs_frame_delta_y"], 6)
        window = list(window_rows(row, a, b))[-1]
        self.assertEqual((window["start"], window["end"], window["a_bits"]), (2, 4, 512))

    def test_thresholds_and_unknown_recodes(self):
        a = point([30] * 4, [400] * 4, [1, 1, 1, 1])
        b = point([29.5] * 4, [480, 480, 320, 320], [3, 0, 0, 0])
        self.assertEqual(compare(a, b, "exact")["signals"], "")
        c = point([30, 29, 30, 29], [488, 480, 312, 320], [4, 2, 0, 0])
        row = compare(a, c, "exact")
        self.assertEqual(
            set(row["signals"].split()),
            {"p95_jump_y", "p95_bits", "peak_bits", "frame_recodes", "more_recodes"},
        )
        self.assertEqual(row["recodes_delta"], 2)
        self.assertEqual(row["max_frame_recodes_delta"], 3)
        self.assertNotIn("recodes_delta", compare(point([30] * 4), b, "exact"))

    def test_paired_jumps_are_distinct_from_jump_quantiles(self):
        a, b = point([31, 33, 33]), point([31, 31, 33])
        row = compare(a, b, "exact")
        self.assertEqual(row["delta_p95_jump_y"], 0)
        self.assertEqual(row["paired_p95_jump_delta_y"], 2)

    def test_matching_and_keys(self):
        self.assertEqual(match(100, 100, 1), "exact")
        self.assertEqual(match(100, 101, 1), "near")
        self.assertEqual(match(100, 99, 1), "near")
        self.assertEqual(match(100, 98, 1), "different")
        a, b = point([30] * 4), point([30] * 4, keys=[0, 3])
        self.assertEqual(conflicts(a.meta, b.meta), ["keys"])
        info = {}
        rows = list(comparisons({1: a}, {1: b}, {1, 2}, 1, False, info))
        self.assertEqual([x["signals"] for x, _, _ in rows], ["keys", "missing_a missing_b"])
        self.assertIn("invalid", info)

    def test_matched_bitstream_validates_raw_samples_and_scores(self):
        a = point([31, 32], ivf_sha256="b", raw_sha256="a")
        b = point([30, 31], ivf_sha256="b", raw_sha256="c")
        self.assertIn("decode_mismatch", conflicts(a.meta, b.meta))
        with self.assertRaisesRegex(ValueError, "same stream"):
            compare(a, b, "exact")

    def test_no_extrapolation_or_smoothing_of_jumps(self):
        a = point([30, 32, 34], [100] * 3)
        b = point([34, 32, 30], [400] * 3)
        m = bracket([a, b], 600)
        self.assertEqual(m.windows, [32, 32])
        self.assertEqual(m.meta["p95_jump_y"], 2)
        self.assertIsNone(m.retries)
        self.assertEqual(m.samples, [])
        self.assertIn(
            "window_order_conflict",
            compare(m, point([31] * 3, [200] * 3), "interpolated")["signals"],
        )
        for target in (299, 1201):
            with self.assertRaisesRegex(ValueError, "outside"):
                bracket([a, b], target)

    def test_bracketing_and_missing_ladder(self):
        a, b = ladder(100), ladder(110)
        points = list(a.values())
        for alt in (points[::-1], points[:1] * 4):
            with self.assertRaisesRegex(ValueError, "duplicate"):
                shared_knots(points, alt)
        with self.assertRaisesRegex(ValueError, "fewer than four"):
            shared_knots(points, points[1:])
        with self.assertRaisesRegex(ValueError, "no common"):
            shared_knots(points, list(ladder(1600).values()))
        summary = {}
        pairs = list(comparisons(a, b, set(a), 1, False, summary))
        self.assertEqual(summary["knots"], 6)
        self.assertEqual([r["mode"] for r, _, _ in pairs], ["different"] * 4 + ["interpolated"] * 6)
        self.assertTrue(all(r["rate_gap_pct"] == 0 for r, _, _ in pairs[4:]))
        self.assertTrue(all("delta_worst_s_y" not in r for r, _, _ in pairs[:4]))
        b[4].meta["keys"] = [0, 1]
        info = {}
        self.assertEqual(len(list(comparisons(a, b, set(a), 1, False, info))), 4)
        self.assertIn("invalid", info)

    def test_different_target_matches_remain_measured(self):
        a, b = ladder(100), ladder(200)
        pairs = list(comparisons(a, b, set(a), 1, False, {}))
        self.assertEqual([r["mode"] for r, _, _ in pairs].count("cross-exact"), 3)
        self.assertFalse(any(r["mode"] == "interpolated" for r, _, _ in pairs))
        b = ladder(199)
        pairs = list(comparisons(a, b, set(a), 1, False, {}))
        self.assertEqual([r["mode"] for r, _, _ in pairs].count("cross-near"), 3)


class Receipts(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.folder = self.root / "arm" / "point"
        self.folder.mkdir(parents=True)
        stream = struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"AV02", 64, 64, 2, 1, 2, 0)
        stream += b"".join(struct.pack("<IQ", 32, i) + bytes(32) for i in range(2))
        (self.folder / "out.ivf").write_bytes(stream)
        proc = {"exit": 0, "argv": ["splot", "encode", "in", "--two-pass"]}
        self.meta = dict(
            point([30, 30]).meta,
            engine="splot",
            passes=2,
            preset=8,
            ivf_sha256=hashlib.sha256(stream).hexdigest(),
            raw_sha256="f" * 64,
            immediate=2,
            implicit=0,
            processes=[proc],
            analysis_bytes=0,
        )
        for k in ("scores", "reference", "validate", "inspect", "decode"):
            self.write(k, {"exit": 0})
        self.write("packets", {"bits": [256, 256], "pts": [0, 1]})
        self.write("encode1", proc)
        self.write("encoded", self.meta)
        self.write("scored", self.meta)
        (self.folder / "encode1.stderr").write_text("")
        (self.folder / "scores.stdout").write_text(
            "kind,index,xpsnr_y\nframe,0,30\nframe,1,30\nvideo,2,30\n"
        )

    def write(self, k, value):
        (self.folder / (k + ".json")).write_text(json.dumps(value))

    def test_end_to_end_and_stale_ivf(self):
        args = options([str(self.root / "out"), str(self.folder.parent), str(self.folder.parent)])
        summary = export(args)
        self.assertEqual(summary[0]["exact_complete"], 1)
        self.assertFalse(summary[0]["full_exact_coverage"])
        with (args.out / "measured.csv").open() as f:
            self.assertEqual(next(csv.DictReader(f))["delta_last_s_y"], "0.0")
        self.assertNotIn(str(self.root), (args.out / "points.csv").read_text())
        args.out = self.root / "other"
        (self.folder / "out.ivf").write_bytes(b"bad")
        with self.assertRaisesRegex(ValueError, "stale IVF"):
            export(args)

    def test_wrong_pass_and_tampered_packet(self):
        args = options([str(self.root / "out"), str(self.folder.parent), str(self.folder.parent)])
        self.write("packets", {"bits": [128, 384], "pts": [0, 1]})
        with self.assertRaisesRegex(ValueError, "packet record"):
            export(args)
        self.write("packets", {"bits": [256, 256], "pts": [0, 1]})
        self.meta["processes"][0]["argv"].pop()
        self.write("encode1", self.meta["processes"][0])
        self.write("encoded", self.meta)
        self.write("scored", self.meta)
        args.out = self.root / "other"
        with self.assertRaisesRegex(ValueError, "pass selection"):
            export(args)


if __name__ == "__main__":
    unittest.main()
