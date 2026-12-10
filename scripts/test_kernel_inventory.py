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

from kernel_catalog import read_catalogs
from kernel_inventory import (
    build_inventory,
    load_declarations,
    text_inventory,
    validate_declared_rows,
)
from test_kernel_selection import ROOT, catalog_case


def _producer(target, binary, *, cpu="CPU", host_features=None, profile="release"):
    return {
        "target": target,
        "binary_sha256": binary,
        "cpu": [cpu],
        "profile": profile,
        "host_features": host_features,
    }


def _row(selector, workload, impl, *, target, binary, isa=None, kind="native-simd",
         policy="auto", backend="avx2", dispatch=False, host_features=None, mode="list"):
    row = catalog_case(
        selector,
        impl,
        workload_id=workload,
        requested_policy=policy,
        resolved_backend=backend,
        production_dispatch=dispatch,
        implementation_kind=kind,
        implementation_isa=isa,
        mode=mode,
    )
    row["producer"] = _producer(target, binary, host_features=host_features)
    return row


class KernelInventoryTest(unittest.TestCase):
    def setUp(self):
        self.declarations = load_declarations(ROOT)

    def test_declarations_derived_from_rust_families(self):
        by_id = {d["body_id"]: d for d in self.declarations}
        self.assertIn("subpel.byte-put.cell.avx2", by_id)
        self.assertIn("subpel.byte-put.strips.avx2", by_id)
        self.assertEqual(by_id["subpel.byte-put.cell.avx2"]["target"], "x86_64")
        self.assertEqual(by_id["subpel.byte-put.cell.avx2"]["required_features"], ["avx2"])
        for suffix, feats in (
            ("mla", ["neon"]),
            ("sdot", ["neon", "dotprod"]),
            ("usdot", ["neon", "dotprod", "i8mm"]),
            ("shared", ["neon"]),
        ):
            body = by_id[f"subpel.byte.neon.{suffix}"]
            self.assertEqual(body["target"], "aarch64")
            self.assertEqual(body["required_features"], feats)
        self.assertIn("wide.paeth_u8.avx512", by_id)
        self.assertEqual(by_id["wide.paeth_u8.avx512"]["required_features"], ["avx512"])

    def test_rejects_arm_body_id_and_undeclared_direct_body_under_x86_producer(self):
        x86 = "x86_64-unknown-linux-gnu"
        binary = "a" * 64
        arm_id_on_x86 = _row(
            "subpel/8/8x8/2d/byte-put/forged",
            "subpel/8/8x8/2d/byte-put",
            "subpel.byte.neon.sdot",
            target=x86,
            binary=binary,
            isa="avx2",
            backend="avx2",
        )
        with self.assertRaisesRegex(ValueError, "aarch64.*x86_64-unknown-linux-gnu"):
            validate_declared_rows([arm_id_on_x86], self.declarations)

        undeclared = _row(
            "subpel/8/8x8/2d/byte-put/shadow",
            "subpel/8/8x8/2d/byte-put",
            "subpel.byte-put.shadow.avx2",
            target=x86,
            binary=binary,
            isa="avx2",
            backend="avx2",
        )
        with self.assertRaisesRegex(ValueError, "not declared for 'subpel.byte-put'"):
            validate_declared_rows([undeclared], self.declarations)

        # Generic SIMD portable, reference, copy-only controls and non-migrated x86 operations stay accepted.
        for workload, kind, impl, isa in (
            ("subpel/8/8x8/2d/byte-put", "generic-simd", "subpel.byte-put.portable.avx2", "avx2"),
            ("subpel/8/8x8/2d/byte-put", "reference", "scalar-reference.byte-put", None),
            ("subpel/8/8x8/2d/byte-put", "control", "copy-only", None),
            ("subpel/8/8x8/2d-clamped/cell-windows", "native-simd", "subpel.cell-windows.avx2", "avx2"),
        ):
            row = _row(
                f"{workload}/{kind}",
                workload,
                impl,
                target=x86,
                binary=binary,
                isa=isa,
                kind=kind,
                backend="avx2",
            )
            validate_declared_rows([row], self.declarations)

    def test_avx2_forced_on_avx512_cpu_marks_wide_not_runnable_and_spots_missing_body(self):
        x86 = "x86_64-unknown-linux-gnu"
        binary = "1" * 64
        features = {"sse2": True, "popcnt": True, "avx2": True, "avx512f": True}
        rows = [
            _row(
                "subpel/8/8x8/2d/byte-put/dispatch",
                "subpel/8/8x8/2d/byte-put",
                "subpel.byte-put.cell.avx2",
                target=x86,
                binary=binary,
                isa="avx2",
                policy="avx2",
                backend="avx2",
                dispatch=True,
                host_features=features,
            ),
            _row(
                "subpel/8/8x8/2d/byte-put/cell",
                "subpel/8/8x8/2d/byte-put",
                "subpel.byte-put.cell.avx2",
                target=x86,
                binary=binary,
                isa="avx2",
                policy="avx2",
                backend="avx2",
                host_features=features,
            ),
        ]
        inv = {e["body_id"]: e for e in build_inventory(rows, self.declarations)}
        cell = inv["subpel.byte-put.cell.avx2"]
        self.assertTrue(cell["compiled"])
        self.assertTrue(cell["runnable"])
        self.assertEqual(cell["coverage"], "covered")
        self.assertEqual(cell["production_chosen"], {"subpel/8/8x8/2d/byte-put": "subpel.byte-put.cell.avx2"})
        self.assertEqual(cell["verified_binaries"], "unknown")

        # Strips is runnable on AVX2 but absent from rows -> visible coverage gap.
        strips = inv["subpel.byte-put.strips.avx2"]
        self.assertTrue(strips["compiled"])
        self.assertTrue(strips["runnable"])
        self.assertEqual(strips["coverage"], "missing")

        # AVX-512 wide kernel is compiled on x86_64, but policy forced AVX2 -> not runnable.
        wide = inv["wide.paeth_u8.avx512"]
        self.assertTrue(wide["compiled"])
        self.assertFalse(wide["runnable"])
        self.assertEqual(wide["coverage"], "not-runnable")

        # ARM body is not compiled on x86_64.
        neon = inv["subpel.byte.neon.sdot"]
        self.assertFalse(neon["compiled"])
        self.assertFalse(neon["runnable"])
        self.assertEqual(neon["coverage"], "not-compiled")

    def test_sdot_host_without_i8mm_and_vertical_shared_body(self):
        arm = "aarch64-unknown-linux-gnu"
        binary = "2" * 64
        features = {"neon": True, "dotprod": True, "i8mm": False}
        rows = [
            _row(
                "subpel/8/16x16/horizontal/byte-put/dispatch",
                "subpel/8/16x16/horizontal/byte-put",
                "subpel.byte.neon.sdot",
                target=arm,
                binary=binary,
                isa="neon+dotprod",
                backend="neon",
                dispatch=True,
                host_features=features,
            ),
            _row(
                "subpel/8/16x16/horizontal/byte-put/mla",
                "subpel/8/16x16/horizontal/byte-put",
                "subpel.byte.neon.mla",
                target=arm,
                binary=binary,
                isa="neon",
                backend="neon",
                host_features=features,
            ),
            _row(
                "subpel/8/16x16/horizontal/byte-put/sdot",
                "subpel/8/16x16/horizontal/byte-put",
                "subpel.byte.neon.sdot",
                target=arm,
                binary=binary,
                isa="neon+dotprod",
                backend="neon",
                host_features=features,
            ),
            _row(
                "subpel/8/16x16/vertical/byte-put/fallback-control",
                "subpel/8/16x16/vertical/byte-put",
                "subpel.byte.neon.shared",
                target=arm,
                binary=binary,
                isa="neon",
                backend="neon",
                dispatch=True,
                host_features=features,
            ),
        ]
        verified = [dict(rows[2], mode="verify")]
        inv = {e["body_id"]: e for e in build_inventory(rows, self.declarations, verified_rows=verified)}
        self.assertEqual(inv["subpel.byte.neon.mla"]["coverage"], "covered")
        self.assertEqual(inv["subpel.byte.neon.sdot"]["coverage"], "covered")
        self.assertEqual(inv["subpel.byte.neon.sdot"]["verified_binaries"], [binary])
        self.assertEqual(inv["subpel.byte.neon.mla"]["verified_binaries"], "unknown")
        self.assertFalse(inv["subpel.byte.neon.usdot"]["runnable"])
        self.assertEqual(inv["subpel.byte.neon.usdot"]["coverage"], "not-runnable")
        shared = inv["subpel.byte.neon.shared"]
        self.assertEqual(shared["coverage"], "covered")
        self.assertEqual(
            shared["production_chosen"]["subpel/8/16x16/vertical/byte-put"],
            "subpel.byte.neon.shared",
        )
        self.assertEqual(
            shared["production_chosen"]["subpel/8/16x16/horizontal/byte-put"],
            "subpel.byte.neon.sdot",
        )
        self.assertIn("subpel.byte.neon.shared", text_inventory(shared))

    def test_older_snapshot_without_host_features_marks_unobserved_as_unknown(self):
        arm = "aarch64-apple-darwin"
        binary = "3" * 64
        rows = [
            _row(
                "subpel/8/16x16/horizontal/byte-put/mla",
                "subpel/8/16x16/horizontal/byte-put",
                "subpel.byte.neon.mla",
                target=arm,
                binary=binary,
                isa="neon",
                backend="neon",
                host_features=None,
            ),
        ]
        inv = {e["body_id"]: e for e in build_inventory(rows, self.declarations)}
        self.assertEqual(inv["subpel.byte.neon.mla"]["runnable"], "unknown")
        self.assertEqual(inv["subpel.byte.neon.mla"]["coverage"], "covered")
        self.assertEqual(inv["subpel.byte.neon.usdot"]["runnable"], "unknown")
        self.assertEqual(inv["subpel.byte.neon.usdot"]["coverage"], "unknown")
        self.assertEqual(inv["subpel.byte.neon.usdot"]["verified_binaries"], "unknown")

    def test_cross_host_and_cross_binary_states_remain_isolated(self):
        x86_bin = "4" * 64
        arm_bin_a = "5" * 64
        arm_bin_b = "6" * 64
        rows = [
            _row(
                "subpel/8/8x8/2d/byte-put/cell",
                "subpel/8/8x8/2d/byte-put",
                "subpel.byte-put.cell.avx2",
                target="x86_64-unknown-linux-gnu",
                binary=x86_bin,
                isa="avx2",
                backend="avx2",
                host_features={"sse2": True, "popcnt": True, "avx2": True, "avx512f": False},
            ),
            _row(
                "subpel/8/16x16/horizontal/byte-put/sdot",
                "subpel/8/16x16/horizontal/byte-put",
                "subpel.byte.neon.sdot",
                target="aarch64-apple-darwin",
                binary=arm_bin_a,
                isa="neon+dotprod",
                backend="neon",
                host_features={"neon": True, "dotprod": True, "i8mm": True},
                mode="verify",
            ),
            _row(
                "subpel/8/16x16/horizontal/byte-put/sdot",
                "subpel/8/16x16/horizontal/byte-put",
                "subpel.byte.neon.sdot",
                target="aarch64-apple-darwin",
                binary=arm_bin_b,
                isa="neon+dotprod",
                backend="neon",
                host_features={"neon": True, "dotprod": True, "i8mm": True},
                mode="list",
            ),
        ]
        entries = build_inventory(rows, self.declarations)
        sdot_by_bin = {
            e["producer"]["binary_sha256"]: e
            for e in entries
            if e["body_id"] == "subpel.byte.neon.sdot"
        }
        self.assertFalse(sdot_by_bin[x86_bin]["compiled"])
        self.assertEqual(sdot_by_bin[arm_bin_a]["verified_binaries"], [arm_bin_a])
        self.assertEqual(sdot_by_bin[arm_bin_b]["verified_binaries"], "unknown")

    def test_offline_cli_inventory_and_catalog_rejects_cross_target_body_id(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "x86.json"
            catalog = {
                "version": 1,
                "producer": {
                    "target": "x86_64-unknown-linux-gnu",
                    "cpu": ["AMD EPYC"],
                    "revision": "a" * 40,
                    "profile": "release",
                    "rustc": "rustc 1.100.0",
                    "binaries": {"splot_recon": "b" * 64},
                    "affinity_cpus": [0, 1],
                    "host_features": {"sse2": True, "popcnt": True, "avx2": True, "avx512f": False},
                },
                "cases": [
                    catalog_case(
                        "subpel/8/8x8/2d/byte-put/cell",
                        "subpel.byte-put.cell.avx2",
                        workload_id="subpel/8/8x8/2d/byte-put",
                        resolved_backend="avx2",
                        implementation_kind="native-simd",
                        implementation_isa="avx2",
                    ),
                ],
            }
            path.write_text(json.dumps(catalog))
            main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
            args = [
                "kernel-suite.py", "list", "--catalog", str(path),
                "--inventory", "--case", "subpel.byte-put", "--json",
            ]
            stream = io.StringIO()
            with (
                patch.object(sys, "argv", args),
                contextlib.redirect_stdout(stream),
                patch("subprocess.check_output", side_effect=AssertionError("Offline mode ran subprocess")),
            ):
                main()
            entries = [json.loads(line) for line in stream.getvalue().splitlines()]
            by_id = {e["body_id"]: e for e in entries}
            self.assertEqual(by_id["subpel.byte-put.cell.avx2"]["coverage"], "covered")
            self.assertEqual(by_id["subpel.byte-put.strips.avx2"]["coverage"], "missing")

            # Tamper body ID to an ARM declared body while keeping x86 ISA -> must still reject,
            # even if a forged nested producer field is injected into the case.
            catalog["cases"][0]["implementation"] = "subpel.byte.neon.sdot"
            path.write_text(json.dumps(catalog))
            with self.assertRaisesRegex(ValueError, "subpel.byte.neon.sdot.*x86_64-unknown-linux-gnu"):
                list(read_catalogs([path], {"splot_recon"}))
            catalog["cases"][0]["producer"] = {"target": "aarch64-apple-darwin"}
            path.write_text(json.dumps(catalog))
            with self.assertRaisesRegex(ValueError, "nested producer metadata"):
                list(read_catalogs([path], {"splot_recon"}))

    def test_distinct_host_features_and_affinity_stay_separate_regardless_of_order(self):
        arm = "aarch64-unknown-linux-gnu"
        binary = "9" * 64
        with_i8mm = _row(
            "subpel/8/16x16/horizontal/byte-put/sdot",
            "subpel/8/16x16/horizontal/byte-put",
            "subpel.byte.neon.sdot",
            target=arm,
            binary=binary,
            isa="neon+dotprod",
            backend="neon",
            host_features={"neon": True, "dotprod": True, "i8mm": True},
        )
        with_i8mm["producer"]["affinity_cpus"] = [0, 1]
        without_i8mm = _row(
            "subpel/8/16x16/horizontal/byte-put/sdot",
            "subpel/8/16x16/horizontal/byte-put",
            "subpel.byte.neon.sdot",
            target=arm,
            binary=binary,
            isa="neon+dotprod",
            backend="neon",
            host_features={"neon": True, "dotprod": True, "i8mm": False},
        )
        without_i8mm["producer"]["affinity_cpus"] = [2, 3]
        for order in ([with_i8mm, without_i8mm], [without_i8mm, with_i8mm]):
            usdot = [
                e for e in build_inventory(order, self.declarations)
                if e["body_id"] == "subpel.byte.neon.usdot"
            ]
            self.assertEqual(len(usdot), 2)
            by_i8mm = {e["producer"]["host_features"]["i8mm"]: e for e in usdot}
            self.assertEqual(by_i8mm[True]["coverage"], "missing")
            self.assertEqual(by_i8mm[True]["producer"]["affinity_cpus"], [0, 1])
            self.assertEqual(by_i8mm[False]["coverage"], "not-runnable")
            self.assertEqual(by_i8mm[False]["producer"]["affinity_cpus"], [2, 3])

    def test_live_inventory_builds_with_explicit_native_target(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "splot_recon"
            binary.write_bytes(b"bin")
            main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
            args = ["kernel-suite.py", "list", "--inventory", "--suite", "splot_recon", "--json"]
            seen_commands = []

            def fake_check_output(cmd, **_kwargs):
                seen_commands.append(cmd)
                return json.dumps({
                    "reason": "compiler-artifact",
                    "executable": str(binary),
                    "target": {"name": "splot_recon"},
                    "profile": {"test": True},
                })

            row = catalog_case(
                "subpel/8/16x16/horizontal/byte-put/mla",
                "subpel.byte.neon.mla",
                workload_id="subpel/8/16x16/horizontal/byte-put",
                resolved_backend="neon",
                implementation_kind="native-simd",
                implementation_isa="neon",
            )
            source = {
                "target": "aarch64-apple-darwin",
                "cpu": ["Apple"],
                "rustc": "rustc 1.100.0",
                "host_features": {"neon": True, "dotprod": False, "i8mm": False},
            }
            stream = io.StringIO()
            with (
                patch.object(sys, "argv", args),
                patch("subprocess.check_output", side_effect=fake_check_output),
                patch("kernel_catalog.host_info", return_value=source),
                patch.dict(main.__globals__, run_suite=lambda *_a, **_kw: [row]),
                contextlib.redirect_stdout(stream),
            ):
                main()
            self.assertEqual(len(seen_commands), 1)
            self.assertIn("--target", seen_commands[0])
            idx = seen_commands[0].index("--target")
            self.assertEqual(seen_commands[0][idx + 1], "aarch64-apple-darwin")

    def test_adding_one_rust_declaration_surfaces_without_cli_edits(self):
        with tempfile.TemporaryDirectory() as directory:
            temp_root = Path(directory)
            for rel in (
                "crates/splot-recon/src/subpel_mc/eight_bit/avx2.rs",
                "crates/splot-recon/src/subpel_mc/eight_bit/neon/dot.rs",
                "crates/splot-recon/src/wide_kernels.rs",
            ):
                dst = temp_root / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                dst.write_text((ROOT / rel).read_text(encoding="utf-8"), encoding="utf-8")
            avx2_path = temp_root / "crates/splot-recon/src/subpel_mc/eight_bit/avx2.rs"
            extra = (
                '    "trial" => {\n'
                '        id: "subpel.byte-put.trial.avx2",\n'
                '        isa: "avx2",\n'
                '        features: ["avx2"],\n'
                '        constraints: "8x8 filtered trial",\n'
                '        admits: fits,\n'
                '        call: put_strips,\n'
                '    },\n'
            )
            text = avx2_path.read_text(encoding="utf-8")
            avx2_path.write_text(text.replace('    "strips" => {', extra + '    "strips" => {', 1), encoding="utf-8")
            decls = load_declarations(temp_root)
            by_id = {d["body_id"]: d for d in decls}
            self.assertIn("subpel.byte-put.trial.avx2", by_id)
            x86 = "x86_64-unknown-linux-gnu"
            features = {"sse2": True, "popcnt": True, "avx2": True, "avx512f": False}
            rows = [
                _row(
                    "subpel/8/8x8/2d/byte-put/cell",
                    "subpel/8/8x8/2d/byte-put",
                    "subpel.byte-put.cell.avx2",
                    target=x86,
                    binary="7" * 64,
                    isa="avx2",
                    backend="avx2",
                    host_features=features,
                ),
            ]
            inv = {e["body_id"]: e for e in build_inventory(rows, decls)}
            self.assertEqual(inv["subpel.byte-put.trial.avx2"]["coverage"], "missing")


if __name__ == "__main__":
    unittest.main()
