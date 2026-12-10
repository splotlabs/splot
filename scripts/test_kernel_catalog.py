# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import contextlib
import io
import json
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch

from kernel_catalog import read_catalogs, snapshot
from test_kernel_selection import ROOT, catalog_case


class KernelCatalogTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def save(self, name, target, cpu, implementation, selector, revision="a" * 40):
        path = self.root / name
        source = {
            "target": target, "cpu": [cpu], "revision": revision, "profile": "release",
            "rustc": "rustc 1.100.0", "binaries": {"splot_recon": "b" * 64},
        }
        isa = "neon" if target.startswith("aarch64") else "avx2"
        case = catalog_case(selector, implementation, resolved_backend=isa,
                            implementation_kind="generic-simd", implementation_isa=isa)
        path.write_text(json.dumps({"version": 1, "producer": source, "cases": [case]}))
        return path

    def test_offline_alternatives_preserve_native_origins(self):
        x86 = self.save("x86.json", "x86_64-unknown-linux-gnu", "Intel", "same-id", "linux")
        arm = self.save("arm.json", "aarch64-apple-darwin", "Apple", "same-id", "mac")
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        args = ["kernel-suite.py", "list", "--catalog", str(x86), "--catalog", str(arm),
                "--catalog", str(arm), "--alternatives", "--case", "linux", "--json"]
        stream = io.StringIO()
        with (patch.object(sys, "argv", args), contextlib.redirect_stdout(stream),
              patch("subprocess.check_output", side_effect=AssertionError("Offline discovery started a process"))):
            main()
        group = json.loads(stream.getvalue())
        self.assertEqual(
            [(row["selector"], row["implementation_isa"], row["producer"]["target"])
             for row in group["alternatives"]],
            [("linux", "avx2", "x86_64-unknown-linux-gnu"), ("mac", "neon", "aarch64-apple-darwin")],
        )

    def test_rejects_mixed_revisions_and_bad_origin(self):
        first = self.save("a.json", "aarch64-apple-darwin", "Apple", "neon", "default")
        other = self.save("b.json", "x86_64-unknown-linux-gnu", "Intel", "avx2", "default", revision="c" * 40)
        with self.assertRaisesRegex(ValueError, "same source revision"):
            list(read_catalogs([first, other], {"splot_recon"}))
        catalog = json.loads(first.read_text())
        catalog["producer"]["cpu"] = []
        first.write_text(json.dumps(catalog))
        with self.assertRaisesRegex(ValueError, "Invalid catalog provenance"):
            list(read_catalogs([first], {"splot_recon"}))

    def test_snapshot_binds_each_suite_binary(self):
        binary = self.root / "fixture"
        binary.write_bytes(b"fixture")
        source = {"revision": "a" * 40}
        rows = [catalog_case("default", "neon")]
        with patch("kernel_catalog.clean_revision", return_value=source["revision"]):
            result = snapshot(self.root, source, {"splot_recon": binary}, rows)
        self.assertEqual(result["cases"], rows)
        self.assertEqual(
            result["producer"]["binaries"]["splot_recon"],
            "f16d05ec6b29248d2c61adb1e9263f78e4f7bace1b955014a2d17872cfe4064d",
        )


if __name__ == "__main__":
    unittest.main()
