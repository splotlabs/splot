# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import csv
import json
import struct
import tempfile
import unittest
from pathlib import Path

from traces import load


class FrameJoin(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "encoded.json").write_text(json.dumps({"fps": "30000/1001", "frames": 3}))
        body = struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"AV02", 160, 96, 30000, 1001, 3, 0)
        for i, size in enumerate((16, 5, 5)):
            body += struct.pack("<IQ", size, i) + bytes(size)
        (self.root / "out.ivf").write_bytes(body)
        self.log = "".join(
            f"analysis-record pass={p} count=3 size=64 capacity=3 growths=1 billed=208\n"
            for p in (1, 2)
        )
        self.log += "rejected pass=2 display=0 attempt=0 q=20 bits=160 room=120\n"
        self.rows = []
        for p in (1, 2):
            self.rows.extend(
                [
                    [p, 0, 9, 0, "Key", 80, 0, p, 160 * (p - 1), 0],
                    [p, 1, 9, 0, "Inter", 48, 40, 1, 0, 0],
                    [p, 2, 7, 2, "Display", 0, 40, 0, 0, ""],
                ]
            )

    def save(self):
        (self.root / "encode1.stderr").write_text(self.log)
        with (self.root / "trace.csv").open("w") as out:
            writer = csv.writer(out)
            writer.writerow(
                [
                    "pass",
                    "display",
                    "pts",
                    "group",
                    "kind",
                    "bits",
                    "display_bits",
                    "attempts",
                    "rejected_bits",
                    "packet",
                ]
            )
            writer.writerows(self.rows)

    def test_exact_display_billing(self):
        self.save()
        a, b = load(self.root)
        self.assertEqual(len(a), len(b))
        self.assertEqual(b[0]["attempts"], 2)
        self.assertEqual(b[1]["bits"], 48)
        self.assertEqual(b[2]["bits"], 0)

    def test_equal_totals_do_not_mask_wrong_packet(self):
        self.rows[4][-1] = 1
        self.save()
        with self.assertRaisesRegex(ValueError, "IVF record"):
            load(self.root)

    def test_unmatched_retries_and_truncation(self):
        self.log = self.log.split("rejected")[0]
        self.save()
        with self.assertRaisesRegex(ValueError, "attempts"):
            load(self.root)
        self.rows.pop()
        self.save()
        with self.assertRaisesRegex(ValueError, "length"):
            load(self.root)
