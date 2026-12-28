# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import struct
import tempfile
import unittest
from fractions import Fraction
from pathlib import Path

from measure import (
    bd,
    check_pairs,
    ivf,
    rate_metrics,
    split_check,
    temporal,
    verify_input,
)


class Contracts(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.file = Path(tmp.name, "x.ivf")
        self.base = [
            {
                "target_kbps": 2**i,
                "actual_kbps": 2**i,
                "xpsnr_y": 25 + i,
                "frames": 7,
                "input_sha256": "a" * 64,
                "fps": "30000/1001",
                "keyint": 120,
                "keys": [0],
            }
            for i in range(4)
        ]

    def test_hash_and_split(self):
        self.file.write_bytes(b"abc")
        with self.assertRaisesRegex(ValueError, "input SHA-256"):
            verify_input(self.file, "0" * 64)
        a = {"title_id": "scene", "input_sha256": "a" * 64, "split": "cal"}
        b = {"title_id": "other", "input_sha256": "b" * 64, "split": "dev"}
        split_check([a, b])
        for key in ["title_id", "input_sha256"]:
            with self.assertRaisesRegex(ValueError, "leaked"):
                split_check([a, {**b, key: a[key]}])

    def test_aa_and_direction(self):
        left, right = check_pairs(self.base, self.base[::-1])
        self.assertAlmostEqual(bd(left, right)["pchip"], 0)
        self.assertFalse(bd(left, right)["crossing"])
        shifted = [{**r, "actual_kbps": r["actual_kbps"] * 0.9} for r in right]
        for kind in ("pchip", "cubic"):
            self.assertAlmostEqual(bd(left, shifted)[kind], -10)
            self.assertAlmostEqual(bd(shifted, left)[kind], 100 / 9)

    def test_invalid_pairs(self):
        a = self.base
        for b in (
            a[:-1],
            a + [a[0]],
            [{**a[0], "keys": [1]}] + a[1:],
            [{**a[0], "keyint": 240}] + a[1:],
            [{**a[0], "input_sha256": "b" * 64}] + a[1:],
        ):
            with self.assertRaises(ValueError):
                check_pairs(a, b)
        for b in (
            a[:-1],
            a[::-1],
            [a[0]] + a[:-1],
            [{**r, "xpsnr_y": r["xpsnr_y"] + 3} for r in a],
            [{**r, "xpsnr_y": r["xpsnr_y"] + 2} for r in a],
            [{**a[0], "xpsnr_y": float("inf")}] + a[1:],
        ):
            with self.assertRaises(ValueError):
                bd(a, b)
        self.assertTrue(
            bd(
                a,
                [
                    {**r, "actual_kbps": r["actual_kbps"] + d}
                    for r, d in zip(a, (0.1, -0.1, 0.1, -0.1))
                ],
            )["crossing"]
        )

    def test_fractional_packet_totals(self):
        fps = Fraction(30000, 1001)
        header = (
            struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 36, b"AV02", 64, 64, 30000, 1001, 2, 0)
            + b"extra"[:4]
        )
        stream = header + struct.pack("<IQ", 7, 1) + b"hidden!" + struct.pack("<IQ", 3, 1) + b"sef"
        self.file.write_bytes(stream)
        sizes, _ = ivf(self.file, 2, fps, sequential=False)
        self.assertEqual(sizes, [56, 24])
        self.assertAlmostEqual(rate_metrics(sizes, fps, 1)["actual_kbps"], 1200 / 1001)
        with self.assertRaisesRegex(ValueError, "PTS"):
            ivf(self.file, 2, fps)
        for length in (4, 31, 34, 36, 39, 48, 54, 55, 60, len(stream) - 1):
            self.file.write_bytes(stream[:length])
            with self.assertRaises(ValueError):
                ivf(self.file, 2, fps, sequential=False)

    def test_implicit_display(self):
        fps = Fraction(30)
        header = struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"AV02", 64, 64, 30, 1, 2, 0)
        self.file.write_bytes(
            header + struct.pack("<IQ", 2, 0) + b"KF" + struct.pack("<IQ", 8, 1) + b"implicit"
        )
        with self.assertRaises(ValueError):
            ivf(self.file, 3, fps)
        bits, pts = ivf(self.file, 3, fps, sequential=False, implicit=True)
        self.assertEqual(pts, [0, 1])
        row = rate_metrics(bits, fps, 1, displayed=3)
        self.assertEqual((row["packets"], row["frames"], row["actual_kbps"]), (2, 3, 0.8))
        data = bytearray(self.file.read_bytes())
        for declared in (0, 3):
            struct.pack_into("<I", data, 24, declared)
            self.file.write_bytes(data)
            self.assertEqual(ivf(self.file, 3, fps, sequential=False, implicit=True), (bits, pts))
            with self.assertRaises(ValueError):
                ivf(self.file, 3, fps, sequential=False)
        struct.pack_into("<I", data, 24, 4)
        self.file.write_bytes(data)
        with self.assertRaisesRegex(ValueError, "declared"):
            ivf(self.file, 3, fps, sequential=False, implicit=True)

    def test_temporal(self):
        row = temporal([35, 33, 27, 26, 38, 38], Fraction(2))
        self.assertEqual((row["worst_at"], row["worst_s_y"], row["last_s_y"]), (2, 26.5, 38))
        self.assertEqual(row["p95_jump_y"], 12)


if __name__ == "__main__":
    unittest.main()
