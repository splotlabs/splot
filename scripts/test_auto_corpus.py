# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import hashlib
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch

import auto_corpus as corpus


class CorpusTest(unittest.TestCase):
    def test_title_and_input_isolation(self):
        manifest = corpus.catalog()
        with (corpus.MANIFEST.parents[1] / "conformance/ewouth-av2.toml").open("rb") as source:
            streams = {s["path"] for s in tomllib.load(source)["stream"]}
        owners, hashes, names = {}, set(), set()
        for split in corpus.SPLITS:
            clips = manifest[split]
            for name, clip in clips.items():
                with self.subTest(name=name):
                    self.assertNotIn(name, names)
                    names.add(name)
                    self.assertRegex(clip["sha256"], "^[a-f0-9]{64}$")
                    self.assertNotIn(clip["sha256"], hashes)
                    hashes.add(clip["sha256"])
                    self.assertEqual(owners.setdefault(clip["title"], split), split)
                    if "source" in clip:
                        path = clip["source"]
                        self.assertEqual(owners.setdefault(path, split), split)
                        if path.endswith(".ivf"):
                            self.assertIn(path, streams)
                    for parent in clip.get("inputs", []):
                        self.assertEqual(clips[parent]["title"], clip["title"])
        self.assertTrue(set(manifest["baseline"]) <= manifest["train"].keys())
        self.assertTrue(all(p["input"] in manifest["train"] for p in manifest["probe"].values()))

    def test_seal_applies_before_cache_and_download(self):
        manifest = corpus.catalog()
        manifest["limits"]["status"] = "provisional"
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "missing"
            with self.assertRaisesRegex(ValueError, "sealed"):
                corpus.prepare(manifest, "final", root, None, [])
            self.assertFalse(root.exists())
            with self.assertRaisesRegex(ValueError, "outside"):
                corpus.prepare(manifest, "train", root, None, [next(iter(manifest["final"]))])
            self.assertEqual(list(root.iterdir()), [])

    def test_seal_prevents_reads_of_a_valid_cached_input(self):
        manifest = corpus.catalog()
        manifest["limits"]["status"] = "provisional"
        data = b"YUV4MPEG2 W2 H2 F30:1 Ip C420jpeg\n" + (b"FRAME\n" + corpus.solid(2, 2, 16)) * manifest["frames"]
        manifest["final"] = {"cached": {"sha256": hashlib.sha256(data).hexdigest()}}
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "cached.y4m").write_bytes(data)
            with patch.object(Path, "open", side_effect=AssertionError("Read a sealed input.")):
                with self.assertRaisesRegex(ValueError, "sealed"):
                    corpus.prepare(manifest, "final", root, None, ["cached"])

    def test_full_generator_and_cache_reject_corruption(self):
        manifest = corpus.catalog()
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            corpus.prepare(manifest, "train", root, None, ["zoom"])
            path = root / "zoom.y4m"
            self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), manifest["train"]["zoom"]["sha256"])
            path.write_bytes(b"corrupt")
            with self.assertRaisesRegex(ValueError, "hash differs"):
                corpus.prepare(manifest, "train", root, None, ["zoom"])
            self.assertEqual(path.read_bytes(), b"corrupt")
            path.unlink()
            manifest["train"]["zoom"]["sha256"] = "0" * 64
            with self.assertRaisesRegex(ValueError, "hash differs"):
                corpus.prepare(manifest, "train", root, None, ["zoom"])
            self.assertEqual(list(root.iterdir()), [])

    def test_mixed_intros_and_common_suffix(self):
        size = 320, 180
        camera = corpus.solid(*size, 53)
        inputs = [camera, corpus.solid(160, 90, 177), corpus.solid(32, 18, 88)]
        for t in (0, 7, 8, 39, 40, 64):
            frames = [corpus.scene(kind, size, t, inputs, (32, 18)) for kind in ("camera", "slate", "screen")]
            self.assertEqual(len({bytes(frame) for frame in frames}), 3 if t < 8 else 1)
            if t < 40:
                self.assertEqual((frames[2][0], frames[2][319]), (177, 88))
            else:
                self.assertEqual(frames[0], camera)

    def test_isolated_logo_and_motion(self):
        size = w, h = 320, 180
        logo = corpus.scene("logo", size, 0, [])
        changed = [divmod(i, w) for i, y in enumerate(logo[:w*h]) if y != 16]
        self.assertEqual(changed, [(y, x) for y in range(90, 98) for x in range(160, 168)])
        for kind in ("pan", "zoom", "rotation"):
            a, b = [corpus.scene(kind, size, t, []) for t in (0, 32)]
            self.assertNotEqual(a, b)
            if kind == "zoom":
                center = h // 2 * w + w // 2
                self.assertEqual(a[center], b[center])
                self.assertNotEqual(a[:32], b[:32])
            if kind == "rotation":
                self.assertEqual(a[:40 * w], b[:40 * w])
            if kind == "pan":
                self.assertEqual(a[64:w], b[:w - 64])
