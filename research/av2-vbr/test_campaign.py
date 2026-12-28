# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import tempfile
import unittest
from pathlib import Path

from campaign import check_passes, commands, encode, tool, y4m


class Protocol(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.path = self.root / "source.y4m"
        self.header = b"YUV4MPEG2 W3 H3 C420p10 F60000:1001 Ip\n"
        self.frame = b"FRAME tag\n" + bytes(34)
        self.path.write_bytes(self.header + self.frame)
        self.job = {
            "keyint": 120,
            "passes": 2,
            "target_kbps": 96,
            "preset": 5,
            "engine": "svt",
            "binary": "true",
            "threads": 1,
        }

    def test_bad_passes(self):
        logs = ["Pass 1/2 Encoding", "Pass 2/2 Encoding"]
        check_passes("svt", 2, ["\n".join(logs)], 100)
        check_passes("avm", 2, logs, 100)
        for engine, text, n in (
            ("svt", logs, 0),
            ("svt", logs[:1], 100),
            ("svt", logs + ["using 1-pass"], 100),
            ("avm", logs[:1], 100),
            ("splot", ["pass 2/2"], 0),
        ):
            with self.assertRaises(ValueError):
                check_passes(engine, 2, text, n, audit=True)
        for field in ("pass.log", "out.ivf"):
            (self.root / field).write_text("stale")
            with self.assertRaisesRegex(ValueError, "stale"):
                encode(self.root, self.path, self.job, y4m(self.path))
            (self.root / field).unlink()
        with self.assertRaisesRegex(ValueError, "unavailable"):
            tool("bogus-non-existent-av2-encoder-3-24")

    def test_profile(self):
        data = y4m(self.path)
        self.assertEqual((data["frames"], data["fps"], data["depth"]), (1, "60000/1001", 10))
        for bad in (
            b"",
            self.header,
            self.header + self.frame[:-1],
            self.header + b"frame\n" + bytes(36),
            self.header.replace(b"Ip", b"It") + self.frame,
        ):
            self.path.write_bytes(bad)
            with self.assertRaises(ValueError):
                y4m(self.path)
        with self.assertRaises(ValueError):
            commands("missing", dict(self.job, passes=0), self.path, data)

    def test_commands(self):
        for encoder in ("svt", "splot", "avm"):
            binary = encoder
            one, two = (
                commands(
                    binary, dict(self.job, engine=encoder, passes=n), self.path, y4m(self.path)
                )
                for n in (1, 2)
            )
            self.assertNotEqual(one, two)
            self.assertEqual(len(two), 2 if encoder == "avm" else 1)
            if encoder == "svt":
                self.assertIn("pass.log", two[0])
            if encoder == "avm":
                self.assertIn("--pass=2", two[1])
            if encoder == "splot":
                self.assertIn("--two-pass", two[0])


if __name__ == "__main__":
    unittest.main()
