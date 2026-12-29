# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Metadata and tiny generated Y4Ms only. SPLOT_BASE points to a stock source checkout."""

import hashlib
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import manifest as m

HERE = Path(__file__).resolve().parent


def sha(data):
    return hashlib.sha256(data).hexdigest()


def generated():
    plan = m.template()
    for i, row in enumerate(plan["titles"]):
        row.update(
            title_id=f"Generated-{i}",
            original_id=f"Studio-{i}",
            aliases=[f"Other{i}"],
            provenance=f"studio/record-{i}",
            rights="Test-only procedural work",
            raw_master=True,
            full_range=False,
            chroma="420jpeg" if row["depth"] == 8 else "420p10",
            source=f"private/file-{i}.y4m",
            input_sha256=sha(f"metadata fixture {i}".encode()),
        )
    return plan


class Metadata(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.repo = Path(os.environ["SPLOT_BASE"])
        cls.deny = m.exclusions(cls.repo)

    def test_cells(self):
        plan = generated()
        rows = m.check_titles(plan, *self.deny)
        self.assertEqual(len(rows), 41)
        for group in ("camera", "grain", "animation", "screen", "mixed"):
            bucket = [r for r in rows if r["class"] == group]
            expected = [
                (720, 8, 900, 500),
                (720, 10, 1799, 1000),
                (1080, 8, 1799, 2000),
                (1080, 10, 900, 1000),
                (2160, 8, 900, 4000),
                (2160, 10, 1799, 8000),
            ]
            self.assertEqual(
                [
                    (r["height"], r["depth"], r["frames"], r["targets_kbps"][0])
                    for r in bucket
                    if r["suite"] == "main"
                ],
                expected,
            )
            self.assertEqual([r["frames"] for r in bucket if r["suite"] == "short"], [60, 120])
        self.assertEqual([r["frames"] for r in rows if r["suite"] == "long"], [8992])

    def rejected(self, **edits):
        plan = generated()
        plan["titles"][0].update(edits)
        with self.subTest(edits=edits), self.assertRaises(ValueError):
            m.check_titles(plan, *self.deny)

    def test_wrong_contract(self):
        for key in generated()["titles"][0]:
            plan = generated()
            del plan["titles"][0][key]
            with self.subTest(key=key), self.assertRaises(ValueError):
                m.check_titles(plan, *self.deny)
        for edits in (
            {"class": "other"},
            {"suite": "short"},
            {"width": 720.0},
            {"height": 640},
            {"split": "cal"},
            {"sdr": 1},
            {"full_range": 0},
            {"raw_master": False},
            {"fps": "30/1"},
            {"depth": 10},
            {"frames": 899},
            {"chroma": "444"},
            {"targets_kbps": [500, 1000, 2000]},
            {"targets_kbps": [500, 2000, 1000, 4000]},
            {"targets_kbps": [500.0, 1000, 2000, 4000]},
            {"aliases": "wrong"},
            {"rights": ""},
            {"rights": "N/A"},
            {"rights": "approval pending"},
            {"provenance": " "},
            {"original_id": None},
            {"aliases": [None]},
            {"input_sha256": "0" * 64},
            {"input_sha256": "aB" * 32},
            {"input_sha256": "short"},
        ):
            self.rejected(**edits)
        plan = generated()
        plan["titles"].pop()
        with self.assertRaisesRegex(ValueError, "41 distinct"):
            m.check_titles(plan, *self.deny)
        plan = generated()
        plan["titles"][0] = dict(plan["titles"][27])
        with self.assertRaisesRegex(ValueError, "duplicate"):
            m.check_titles(plan, *self.deny)

    def test_title_identity(self):
        for edit in (
            {"title_id": "Generated 1"},
            {"aliases": ["Studio_2"]},
            {"original_id": "other3"},
            {"title_id": "generated.4-crop-2160p"},
            {"source": "File-5.y4m"},
            {"provenance": "STUDIO/record-6?x"},
            {"input_sha256": sha(b"metadata fixture 7")},
            {"original_id": "Báy Shore"},
            {"aliases": ["Netflix_DrivingPOV_1080p"]},
            {"title_id": "Sparks-Elevator"},
            {"aliases": ["Blue.sky_2160p"]},
            {"aliases": ["Shaky Fireworks"]},
            {"source": "raw/OldTownCross_720p.y4m"},
            {"title_id": "Mission Control Clip 9"},
            {"original_id": "Big Buck Bunny"},
            {"provenance": "archive/Park%20Joy.y4m"},
            {"title_id": "Red_Kayak"},
            {"title_id": "NetflixDrivingPOV"},
            {"provenance": "urn:studio:VerticalBayshore"},
            {"aliases": ["Wikipedia"]},
            {"source": "Netflix_RollerCoaster.y4m"},
            {"title_id": "still-scroll"},
            {"title_id": "zoom10"},
            {"title_id": "Johnny"},
            {"title_id": "Neon1224-1080p"},
            {"aliases": ["costly-grain-proxy"]},
        ):
            self.rejected(**edit)
        for path in (
            "../alias.y4m",
            "/tmp/x.y4m",
            "a/../x.y4m",
            r"A:\x.y4m",
            "file.ivf",
            "./a.y4m",
        ):
            self.rejected(source=path)

    def test_catalogues(self):
        names, hashes = self.deny
        history = json.loads(m.HISTORY.read_text())
        self.assertEqual(len(history["issue3136"]), 46)
        for group in ("issue3136", "development", "patterns", "raw_planes"):
            for name, digest in history[group].items():
                self.assertIn(digest, hashes)
                self.rejected(aliases=[name])
        self.rejected(input_sha256=history["issue3136"]["crew_4cif.y4m"])
        self.assertIn("eurotrucksimulator2", names)
        self.assertIn("f7a0b3e33f4847fcd38782f4d1786b8f02382f915e65d59b36286982b628fabb", hashes)
        self.assertIn("b769e0296e01f0f757268f809b3097325145666886fc5a880bf8f3b024e6b49c", hashes)
        with tempfile.TemporaryDirectory(dir=HERE) as temp:
            top = Path(temp)
            with self.assertRaises(FileNotFoundError):
                m.exclusions(top)
            changed = top / "history.json"
            changed.write_text("{}")
            with self.assertRaisesRegex(ValueError, "history"):
                m.exclusions(self.repo, changed)

    def test_long_and_boundary_inputs_stay_in_development(self):
        data = json.loads(m.HISTORY.read_text())
        for name in (
            "bridge_close_qcif",
            "bridge_far_qcif",
            "highway_qcif",
            "onset-57",
            "hold-tail-095",
            "Neon1224_3840x2160_2997fps.y4m",
            "Johnny_1280x720_60.y4m",
            "costly-grain.y4m",
        ):
            self.rejected(input_sha256=data["development"][name])
            self.rejected(input_sha256=data["raw_planes"][name])
        for alias in (
            "Bridge",
            "Xiph_bridge_far_4cif.y4m",
            "HIGHWAY_720p_crop",
            "Scroll3094",
        ):
            self.rejected(aliases=[alias])

    def test_cli_and_frozen_manifest(self):
        with tempfile.TemporaryDirectory(dir=HERE) as temp:
            path = Path(temp) / "meta.json"
            cmd = [sys.executable, HERE / "manifest.py", path, "--repo", self.repo]
            result = subprocess.run(cmd, check=False, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            raw = json.dumps(generated()).encode()
            path.write_bytes(raw)
            receipt = json.loads(subprocess.check_output([*cmd, "--expect", sha(raw)]))
            self.assertEqual(receipt["verified_y4m"], 0)
            self.assertEqual(receipt["titles"], 41)
            self.assertEqual(receipt["expected_frames"], 50377)
            self.assertEqual(receipt["expected_plane_bytes"], 424884441600)
            self.assertEqual(receipt["manifest_sha256"], sha(raw))
            with self.assertRaisesRegex(ValueError, "requires"):
                m.validate(path, self.repo, media=path.parent)
            with self.assertRaisesRegex(ValueError, "missing"):
                m.validate(path, self.repo, sha(raw), media=path.parent)
            path.write_bytes(raw + b"\n")
            with self.assertRaisesRegex(ValueError, "manifest SHA-256"):
                m.validate(path, self.repo, sha(raw))
            path.write_text('{"schema": 1, "schema": 1}')
            with self.assertRaisesRegex(ValueError, "duplicate JSON key"):
                m.validate(path, self.repo)


class Media(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=HERE)
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def sample(self, *, depth=8, name="tiny.y4m", anchor=b"", transform=lambda data: data):
        fmt = "420jpeg" if depth == 8 else "420p10"
        header = f"YUV4MPEG2 W4 H2 F30000:1001 Ip C{fmt}\n".encode()
        body = bytes(range(12 if depth == 8 else 24))
        data = transform(header + (b"FRAME" + anchor + b"\n" + body) * 2)
        (self.root / name).write_bytes(data)
        return {
            "width": 4,
            "height": 2,
            "fps": "30000/1001",
            "frames": 2,
            "depth": depth,
            "chroma": fmt,
            "full_range": False,
            "source": name,
            "input_sha256": sha(data),
        }

    def test_exact_hashes_and_frame_count(self):
        for depth in (8, 10):
            row = self.sample(depth=depth, anchor=b" XTAG=1")
            expected = sha(bytes(range(12 if depth == 8 else 24)) * 2)
            self.assertEqual(m.verify_media(self.root, row), expected)
            for edit in (
                {"width": 8},
                {"height": 4},
                {"depth": 12},
                {"chroma": "420"},
                {"fps": "60000/1001"},
                {"frames": 1},
                {"frames": 3},
                {"full_range": True},
                {"input_sha256": sha(b"mismatch")},
            ):
                with self.subTest(edit=edit), self.assertRaises(ValueError):
                    m.verify_media(self.root, row | edit)

    def test_supported_tags_and_blocked_pixels(self):
        for fmt in ("420", "420jpeg", "420mpeg2"):

            def rewrite(raw, fmt=fmt):
                return raw.replace(b"420jpeg", fmt.encode()).replace(b"30000:1001", b"60000:2002")

            row = self.sample(transform=rewrite)
            row["chroma"] = fmt
            digest = m.verify_media(self.root, row)
            with self.assertRaisesRegex(ValueError, "plane digest"):
                m.check_files(self.root, [row], {digest})
        regular = self.sample()
        high = self.sample(name="10bit.y4m", depth=10)
        m.check_files(self.root, [regular, high], set())

    def test_corruption(self):
        for alter in (
            lambda b: b[:-1],
            lambda b: b + b"x",
            lambda b: b.replace(b"FRAME", b"INVALID"),
            lambda b: b.replace(b"FRAME", b"FRAME XCOLORRANGE=FULL"),
            lambda b: b.replace(b"Ip", b"It"),
            lambda b: b.replace(b"Ip", b"Ip W4"),
            lambda b: b.replace(b"Ip", b"Ip XTRANSFER=PQ"),
            lambda b: b.replace(b"420jpeg", b"422"),
            lambda b: b.replace(b"F30000:1001", b"F0:0"),
        ):
            row = self.sample(transform=alter)
            with self.assertRaises(ValueError):
                m.verify_media(self.root, row)

    def test_rewrapped_alias_and_symlink(self):
        row = self.sample()
        alias = self.sample(name="alias.y4m", anchor=b" XCOMMENT=changed")
        self.assertNotEqual(row["input_sha256"], alias["input_sha256"])
        with self.assertRaisesRegex(ValueError, "plane digest"):
            m.check_files(self.root, [row, alias], set())
        symlink = self.root / "link.y4m"
        symlink.symlink_to(row["source"])
        with self.assertRaisesRegex(ValueError, "symlink"):
            m.verify_media(self.root, row | {"source": symlink.name})


if __name__ == "__main__":
    unittest.main()
