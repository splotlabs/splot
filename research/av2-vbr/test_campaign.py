# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import json
import tempfile
import unittest
from pathlib import Path

from campaign import (
    check_passes,
    commands,
    encode,
    inspect,
    read_pass_logs,
    tool,
    verify_nyav2,
    y4m,
)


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

    def test_hidden_key_and_overlay_are_one_access_point(self):
        key = {
            "ivf_frame": {"index": 0, "pts": 0},
            "frame_header_prefix": {"is_key_frame": True},
            "frame_header_core": {
                "frame_type": "key",
                "order_hint_lsb": 0,
                "refresh_frame_flags": 255,
                "immediate_output_frame": False,
                "quantization": {"base_q_idx": 100},
            },
        }
        overlay = {
            "ivf_frame": key["ivf_frame"],
            "frame_header_core": {
                "frame_type": "inter",
                "order_hint_lsb": 0,
                "immediate_output_frame": True,
            },
        }

        def verify(*pictures):
            self.path.write_text(json.dumps(pictures, indent=2))
            return inspect(self.path)

        result = verify(key, overlay)
        self.assertEqual(result["hidden_keys"], [0])
        self.assertEqual(result["keys"], [0])
        self.assertEqual((result["coded"], result["immediate"]), (2, 1))
        with self.assertRaises(ValueError):
            verify(key)
        with self.assertRaises(ValueError):
            verify(key, dict(overlay, ivf_frame={"index": 1, "pts": 0}))
        for field, value in (
            ("order_hint_lsb", 1),
            ("immediate_output_frame", False),
            ("implicit_output_frame", True),
            ("show_existing_frame", True),
        ):
            other = dict(overlay, frame_header_core={**overlay["frame_header_core"], field: value})
            with self.assertRaises(ValueError):
                verify(key, other)
        key["frame_header_core"]["refresh_frame_flags"] = 1
        with self.assertRaises(ValueError):
            verify(key, overlay)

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
        for encoder in ("svt", "splot", "avm", "nyav2"):
            binary = encoder
            one, two = (
                commands(
                    binary, dict(self.job, engine=encoder, passes=n), self.path, y4m(self.path)
                )
                for n in (1, 2)
            )
            self.assertNotEqual(one, two)
            self.assertEqual(len(two), 2 if encoder in ("avm", "nyav2") else 1)
            if encoder == "nyav2":
                self.assertIn("--stats", two[0])
                self.assertIn("--stats-in", two[1])
                self.assertNotIn("--stats-in", one[0])
                self.assertNotIn("--stats", one[0])
            if encoder == "svt":
                self.assertIn("pass.log", two[0])
            if encoder == "avm":
                self.assertIn("--pass=2", two[1])
            if encoder == "splot":
                self.assertIn("--two-pass", two[0])

    def test_external_pass_receipts(self):
        desc = "Stats file   : pass.log\nNum of coding passes   : 2\n"
        avm = [desc, desc + "Summary: 300"]
        check_passes("avm", 2, avm, 91)
        for invalid in [avm[::-1], avm[1:] * 2, [desc] * 2]:
            with self.assertRaises(ValueError):
                check_passes("avm", 2, invalid, 91)
        summary = (
            "2 pictures, 8 bytes in 1.0 s (2 fps), 1 threads, stream digest abcd, reproducible"
        )
        for i in [1, 2]:
            (self.root / f"encode{i}.stdout").write_text(summary)
            (self.root / f"encode{i}.stderr").write_text("")
        logs = read_pass_logs(self.root, "nyav2", 2)
        check_passes("nyav2", 2, logs, 90)
        for invalid in [logs[:1], ["", summary]]:
            with self.assertRaises(ValueError):
                check_passes("nyav2", 2, invalid, 90)
        stats = self.root / "pass.log"
        header = "nyav2-pass-stats 1\ndisplay\tdecode\tbits\n"
        stats.write_text(header + "1\t0\t48\n0\t1\t16\n")
        verify_nyav2(stats, 2, logs[0])
        for bad in [
            "0\t0\t8\n",
            "1\t0\t16\n1\t1\t48\n",
            "0\t1\t16\n1\t0\t48\n",
            "1\t0\t16\n0\t1\t16\n",
        ]:
            stats.write_text(header + bad)
            with self.assertRaises(ValueError):
                verify_nyav2(stats, 2, logs[0])


if __name__ == "__main__":
    unittest.main()
