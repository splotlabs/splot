# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import contextlib
import io
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch

from kernel_catalog import build_overrides, producer, read_catalogs, snapshot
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

    def test_isa_must_match_the_producer_architecture(self):
        for target, isa in (("x86_64-unknown-linux-gnu", "neon+dotprod+i8mm"),
                            ("i686-pc-windows-msvc", "neon"),
                            ("aarch64-apple-darwin", "avx2"),
                            ("armv7-unknown-linux-gnueabihf", "sse4.2")):
            path = self.save("cases.json", target, "CPU", "same-id", "motion/8x8")
            catalog = json.loads(path.read_text())
            row, = catalog["cases"]
            for kind in ("native-simd", "generic-simd"):
                with self.subTest(target=target, isa=isa, kind=kind):
                    row.update(implementation_isa=isa, implementation_kind=kind)
                    path.write_text(json.dumps(catalog))
                    with self.assertRaises(ValueError) as error:
                        list(read_catalogs([path], {"splot_recon"}))
                    for detail in (target, isa, row["selector"]):
                        self.assertIn(detail, str(error.exception))

    def test_unknown_isa_and_legacy_source_remain_observations(self):
        path = self.save("cases.json", "x86_64-unknown-linux-gnu", "CPU", "neon-in-the-ID", "motion/8x8")
        catalog = json.loads(path.read_text())
        row, = catalog["cases"]
        row["implementation_isa"] = "unclassified"
        for legacy in (False, True):
            with self.subTest(legacy=legacy):
                if legacy:
                    del row["implementation_isa"], row["implementation_kind"]
                path.write_text(json.dumps(catalog))
                observed, = read_catalogs([path], {"splot_recon"})
                self.assertEqual(observed.get("implementation_isa"), row.get("implementation_isa"))

    def test_selector_is_unique_within_each_input_catalog(self):
        arm = self.save("arm.json", "aarch64-apple-darwin", "Apple", "neon", "default")
        x86 = self.save("x86.json", "x86_64-unknown-linux-gnu", "Intel", "avx2", "default")
        suites = {"splot_recon"}
        self.assertEqual(len(list(read_catalogs([arm, x86, arm], suites))), 2)
        catalog = json.loads(arm.read_text())
        row, = catalog["cases"]
        for other in (row, dict(row, implementation="contradictory-body")):
            catalog["cases"] = [row, other]
            arm.write_text(json.dumps(catalog))
            with self.assertRaisesRegex(ValueError, "Duplicate kernel selector in splot_recon: default"):
                list(read_catalogs([arm], suites))

    def test_id_lookup_prefers_typed_records_and_keeps_controls(self):
        old = self.save("old.json", "aarch64-apple-darwin", "Apple", "copy-only", "reset")
        data = json.loads(old.read_text())
        row, = data["cases"]
        del row["implementation_isa"], row["implementation_kind"]
        old.write_text(json.dumps(data))
        typed = self.root / "typed.json"
        row.update(implementation_isa=None, implementation_kind="control")
        typed.write_text(json.dumps(data))
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]

        def kinds(*options):
            args = ["kernel-suite.py", "list", "--catalog", str(old), "--json", *options]
            output = io.StringIO()
            with patch.object(sys, "argv", args), contextlib.redirect_stdout(output):
                main()
            return [json.loads(line)["case"].get("implementation_kind") for line in output.getvalue().splitlines()]

        self.assertEqual(kinds("--implementation", "copy-only"), [None])
        self.assertEqual(kinds("--catalog", str(typed)), [None, "control"])
        self.assertEqual(kinds("--catalog", str(typed), "--implementation", "copy-only"), ["control"])

    def test_linux_host_features_use_effective_affinity(self):
        target = "aarch64-unknown-linux-gnu"
        cpuinfo = ("processor: 0\nmodel name: excluded\nFeatures: asimd\n\n"
                   "processor: 1\nCPU implementer: 0x41\nCPU part: 0xd0b\nFeatures: asimd asimddp i8mm\n\n"
                   "processor: 2\nCPU implementer: 0x41\nCPU part: 0xd0b\nFeatures: asimd asimddp")
        with (patch.object(sys, "platform", "linux"), patch("platform.machine", return_value="aarch64"),
              patch.object(os, "sched_getaffinity", create=True, return_value={1, 2}),
              patch("kernel_linux.read", return_value=cpuinfo) as read,
              patch("subprocess.check_output", return_value="host: " + target),
              patch("kernel_catalog.clean_revision", return_value="a" * 40),
              patch("kernel_revision.config_hashes", return_value=[])):
            result = producer(ROOT, "release")
            self.assertEqual(result["cpu"], ["ARM implementer 0x41 part 0xd0b"])
            self.assertEqual(result["affinity_cpus"], [1, 2])
            self.assertEqual(result["host_features"], {"neon": True, "dotprod": True, "i8mm": False})
            read.return_value = cpuinfo.split("\n\nprocessor: 2")[0]
            self.assertEqual(set(producer(ROOT, "release")["host_features"].values()), {None})
            with patch.object(os, "sched_getaffinity", return_value={1}):
                with self.assertRaisesRegex(ValueError, "CPU affinity changed"):
                    snapshot(ROOT, result, {}, [])

    def test_catalog_feature_evidence_and_unknown_history(self):
        path = self.save("cpu.json", "x86_64-unknown-linux-gnu", "Intel", "same-id", "linux")
        def source():
            return next(read_catalogs([path], {"splot_recon"}))["producer"]

        self.assertIsNone(source()["host_features"])
        catalog = json.loads(path.read_text())
        flags = {"sse2": True, "avx2": True, "avx512f": False, "popcnt": None}
        catalog["producer"].update(host_features=flags, affinity_cpus=[1, 5])
        path.write_text(json.dumps(catalog))
        self.assertEqual(source()["host_features"], flags)
        self.assertEqual(source()["affinity_cpus"], [1, 5])
        for overrides in ({"host_features": {"avx2": 1}}, {"host_features": {"i8mm": True}},
                          {"affinity_cpus": [True]}, {"affinity_cpus": [5, 5]}):
            with self.subTest(overrides=overrides):
                path.write_text(json.dumps({**catalog, "producer": {**catalog["producer"], **overrides}}))
                with self.assertRaisesRegex(ValueError, "Invalid catalog CPU"):
                    source()

    def test_snapshot_records_selected_build_overrides_without_secrets_or_paths(self):
        target = "x86_64-unknown-linux-gnu"
        encoded = "CARGO_ENCODED_RUSTFLAGS"
        with patch.dict(os.environ, {"RUSTFLAGS": "-C target-cpu=x86-64", "CARGO_PROFILE_RELEASE_LTO": "thin",
                                    "CARGO_REGISTRY_TOKEN": "private"}, clear=True):
            self.assertEqual(build_overrides(ROOT, target),
                             {"RUSTFLAGS": "-C target-cpu=x86-64", "CARGO_PROFILE_RELEASE_LTO": "thin"})
            os.environ[encoded] = "-C\x1ftarget-feature=+avx2"
            self.assertEqual(build_overrides(ROOT, target),
                             {encoded: os.environ[encoded], "CARGO_PROFILE_RELEASE_LTO": "thin"})
            os.environ[encoded] = "-L\x1f/private/project"
            self.assertRegex(build_overrides(ROOT, target)[encoded], r"^sha256:[0-9a-f]{64}$")

    def test_snapshot_binds_the_binary_that_supplied_the_cases(self):
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        binary = self.root / "fixture"
        source = {"revision": "a" * 40, "target": "aarch64-apple-darwin", "cpu": ["Apple"],
                  "profile": "release", "rustc": "rustc 1.100.0", "config_sha256": ["b" * 64],
                  "artifacts": {}, "overrides": {"RUSTFLAGS": "-C target-cpu=apple-m2"}}
        profile = dict(opt_level="3", debuginfo=0, debug_assertions=False, overflow_checks=False, test=True)
        record = {"reason": "compiler-artifact", "executable": str(binary), "target": {"name": "splot_recon"},
                  "fresh": True, "profile": profile, "features": ["default"]}
        rows = [catalog_case("default", "neon")]
        args = ["kernel-suite.py", "list", "--snapshot", "--suite", "splot_recon"]

        def discover(*_):
            self.assertEqual(binary.read_bytes(), b"fixture")
            if changed:
                binary.write_bytes(b"replacement")
            return rows

        for changed in (False, True):
            binary.write_bytes(b"fixture")
            output = io.StringIO()
            with (self.subTest(changed=changed), patch.object(sys, "argv", args),
                  patch("subprocess.check_output", return_value=json.dumps(record)),
                  patch("kernel_catalog.producer", return_value=source.copy()),
                  patch("kernel_catalog.clean_revision", return_value=source["revision"]),
                  patch.dict(main.__globals__, run_suite=discover), contextlib.redirect_stdout(output)):
                if changed:
                    with self.assertRaisesRegex(SystemExit, "binary changed during discovery"):
                        main()
                    self.assertEqual(output.getvalue(), "")
                else:
                    main()
                    result = json.loads(output.getvalue())
                    path = self.root / "snapshot.json"
                    path.write_text(output.getvalue())
                    origin = next(read_catalogs([path], {"splot_recon"}))["producer"]
                    self.assertEqual(origin["artifact"], {"profile": profile, "features": ["default"]})
                    self.assertEqual(origin["overrides"], source["overrides"])
                    self.assertEqual(origin["config_sha256"], source["config_sha256"])
                    result["producer"]["artifacts"]["splot_recon"]["profile"]["test"] = False
                    path.write_text(json.dumps(result))
                    with self.assertRaisesRegex(ValueError, "artifact profile"):
                        list(read_catalogs([path], {"splot_recon"}))
                    self.assertEqual(result["cases"], rows)
                    self.assertEqual(result["producer"]["binaries"]["splot_recon"],
                                     "f16d05ec6b29248d2c61adb1e9263f78e4f7bace1b955014a2d17872cfe4064d")


if __name__ == "__main__":
    unittest.main()
