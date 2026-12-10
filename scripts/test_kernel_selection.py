# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

from pathlib import Path
import contextlib
import io
import json
import runpy
import subprocess
import sys
import unittest
from unittest.mock import patch

from kernel_selection import Case, alternative_groups, implementations, resolve_exact, select_rows, selection, text_alternatives


ROOT = Path(__file__).resolve().parents[1]
SUITES = {"splot_decode", "motion_transform_kernels", "splot_encode"}


class KernelSelectionTest(unittest.TestCase):
    def test_manifest_has_two_disjoint_selections(self):
        quick = selection(ROOT, "quick", SUITES)
        wider = selection(ROOT, "wider", SUITES)
        self.assertEqual({case.suite for case in quick}, SUITES)
        self.assertEqual({case.suite for case in wider}, SUITES)
        self.assertTrue(set(quick).isdisjoint(wider))
        encoder_cases = selection(ROOT, "quick", SUITES, "splot_encode")
        self.assertEqual({case.suite for case in encoder_cases}, {"splot_encode"})

    def test_wrong_test_or_missing_fixture_fails_before_timing(self):
        case = Case("suite", "expected", "selector")
        for rows in ([], [{"suite": "suite", "test": "other", "selector": "selector"}]):
            with self.subTest(rows=rows), self.assertRaisesRegex(SystemExit, "one exact fixture"):
                list(select_rows([case], "time", lambda _case, _mode: rows))

    def test_parity_and_input_identity_are_required(self):
        case = Case("suite", "test", "selector")

        def read(_, mode):
            return [{
                **case._asdict(),
                "mode": mode,
                "descriptor": {"parity": True},
                "input_fingerprint": "changed" if mode == "time" else "original",
            }]

        with self.assertRaisesRegex(SystemExit, "changed after verify"):
            list(select_rows([case], "time", read))
        with self.assertRaisesRegex(SystemExit, "Check its parity fixture"):
            list(select_rows([case], "list", lambda c, mode: [{**read(c, mode)[0], "descriptor": {}}]))

    def test_exact_cli_routes_a_moved_selector_to_its_owning_test(self):
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        label = "recon/wiener_ns_luma/8bit/16x16"
        args = ["kernel-suite.py", "verify", "--suite", "recon_filter_kernels", "--case", label, "--exact", "--json"]
        owner = "wienerns_filter::tests::kernel_timing_wiener_luma"
        attempts = []

        def discover(binary, suite, test, env, root, mode, *, exact_test=False):
            attempts.append((suite, mode))
            self.assertEqual(env["SPLOT_KERNEL"], label)
            self.assertEqual(env["SPLOT_KERNEL_EXACT"], "1")
            if suite == "recon_filter_kernels":
                return []
            self.assertEqual(suite, "splot_recon")
            if mode != "list":
                self.assertEqual(test, owner)
                self.assertTrue(exact_test)
            return [catalog_case(label, "verified-body", test=owner, mode=mode)]

        stream = io.StringIO()
        with (patch.object(sys, "argv", args), patch("subprocess.check_output"),
              patch.dict(main.__globals__, run_suite=discover,
                         executables=lambda _, suites: dict.fromkeys(suites, "test")),
              contextlib.redirect_stdout(stream)):
            main()
        self.assertEqual(attempts, [("recon_filter_kernels", "list"), ("splot_recon", "list"),
                                   ("splot_recon", "verify")])
        self.assertEqual(json.loads(stream.getvalue())["suite"], "splot_recon")


    def test_scoped_timing_does_not_run_after_failed_parity(self):
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        label = "recon/example/8bit"
        test = "test_module::kernel_timing_example"
        payload = "\t".join([
            "SPLOT_KERNEL_RECORD_V2", "splot_recon", label, label,
            '{"version":1,"parity":true}', "fnv1a64:0000000000000001", "auto", "neon",
            "example", "true", "generic-simd", "neon", "list", "",
        ])

        for mode in ("time", "screen"):
            for exact in (False, True):
                with self.subTest(mode=mode, exact=exact):
                    args = ["kernel-suite.py", mode, "--suite", "splot_recon",
                            "--case", label if exact else "recon/example"]
                    if exact:
                        args.append("--exact")
                    operations = []

                    def run(command, *, env, **_kwargs):
                        if env.get("SPLOT_KERNEL_LIST"):
                            operations.append("list")
                            return subprocess.CompletedProcess(command, 0, stdout=f"test {test} ... {payload}\nok\n")
                        self.assertEqual(env.get("SPLOT_KERNEL_VERIFY"), "1")
                        self.assertEqual(env["SPLOT_KERNEL"], label)
                        self.assertEqual(env["SPLOT_KERNEL_EXACT"], "1")
                        self.assertIn("--exact", command)
                        self.assertNotIn("SPLOT_KERNEL_SCREEN", env)
                        operations.append("verify")
                        return subprocess.CompletedProcess(command, 101, stdout="fixture result differs")

                    output = io.StringIO()
                    with (patch.object(sys, "argv", args), patch("subprocess.check_output"),
                          patch("subprocess.run", side_effect=run),
                          patch.dict(main.__globals__, executables=lambda _, suites: dict.fromkeys(suites, "test")),
                          contextlib.redirect_stdout(output),
                          self.assertRaisesRegex(SystemExit, "fixture result differs")):
                        main()
                    self.assertEqual(operations, ["list", "verify"])
                    self.assertEqual(output.getvalue(), "")


def catalog_case(selector, implementation, **fields):
    return {
        "suite": "splot_recon", "workload_id": "work", "test": "test_group",
        "descriptor": {"version": 1, "parity": True}, "input_fingerprint": "fnv1a64:0000000000000000",
        "selector": selector, "implementation": implementation, "production_dispatch": False,
        "resolved_backend": "neon", "requested_policy": "auto", "mode": "list",
        **fields,
    }


class KernelSuiteOwnershipTest(unittest.TestCase):
    def test_fallback_is_exact_and_keeps_original_suite_precedence(self):
        previous = "recon_filter_kernels"
        label = "recon/wiener_ns_luma/8bit/16x16"
        relocated = catalog_case(label, "current", test="wienerns_filter::tests::kernel_timing_wiener_luma")
        original = dict(relocated, suite=previous, test="reconstruction_filters")
        unrelated = dict(relocated, test="unrelated::kernel_timing_wiener_luma")
        for rows, expected in (([original], original), ([], relocated)):
            by_suite = {previous: rows, "splot_recon": [relocated]}
            self.assertEqual(resolve_exact(previous, label, by_suite.__getitem__), expected)
        self.assertIsNone(resolve_exact(previous, label, {previous: [], "splot_recon": [unrelated]}.__getitem__))
        self.assertIsNone(resolve_exact(previous, "other/selector", {previous: []}.__getitem__))
        legacy = dict(original, descriptor=None)
        by_suite = {previous: [legacy], "splot_recon": [relocated]}
        self.assertEqual(resolve_exact(previous, label, by_suite.__getitem__), legacy)
        self.assertEqual(resolve_exact(previous, label, by_suite.__getitem__, verify=True), relocated)



class KernelAlternativesTest(unittest.TestCase):
    def test_canonical_identity_and_scalar_reference(self):
        rows = [
            catalog_case("target", "neon-dot", production_dispatch=True),
            catalog_case("alias", "neon-dot"),
            catalog_case("reference", "reference.scalar", descriptor={"parity": True, "version": 1}),
            catalog_case("other-suite", "other", suite="splot_core"),
            catalog_case("other-workload", "other", workload_id="other"),
            catalog_case("changed-layout", "other", descriptor={"version": 1, "parity": True, "stride": 32}),
            catalog_case("changed-input", "other", input_fingerprint="fnv1a64:0000000000000001"),
            catalog_case("no-parity", "other", descriptor={"version": 1, "parity": False}),
            catalog_case("copy", "copy-only"),
            catalog_case("reset", "different-reset-id", implementation_kind="control"),
            catalog_case("unknown", "unknown"),
        ]
        group, = alternative_groups(rows, "target", exact=True)
        self.assertEqual(group["suite"], "splot_recon")
        self.assertEqual(
            [(row["selector"], row["production_dispatch"]) for row in group["alternatives"]],
            [("alias", False), ("target", True), ("reference", False)],
        )
        self.assertIn("production dispatch", text_alternatives(group))
        self.assertEqual(list(alternative_groups(rows, "changed-")), [])

    def test_aliases_do_not_establish_an_alternative(self):
        rows = [catalog_case("a", "same"), catalog_case("b", "same", production_dispatch=True)]
        self.assertEqual(list(alternative_groups(rows)), [])

    def test_legacy_and_typed_film_grain_records_are_one_choice(self):
        label = "film-grain/apply-luma/8bit/u8/bytes/65"
        old = catalog_case(label, "film-grain.luma.bytes.avx2", workload_id=label,
                           test="film_grain::tests::registered::kernel_timing_film_grain",
                           requested_policy="avx2", resolved_backend="avx2",
                           input_fingerprint="fnv1a64:2060399ebd1c1dd1")
        typed = dict(old, implementation_kind="generic-simd", implementation_isa="avx2")
        for rows in ([old, typed], [typed, old]):
            self.assertEqual(list(alternative_groups(rows)), [])
            self.assertEqual(list(implementations(rows)), list(implementations([typed])))
        unknown, = implementations([old])
        self.assertEqual(unknown["implementation_kind"], "unknown")
        other_host = dict(old, producer={"target": "x86_64-unknown-linux-gnu"})
        self.assertEqual(list(alternative_groups([typed, other_host])), [])
        self.assertEqual(len(list(implementations([typed, other_host]))), 2)

    def test_v2_body_identity_distinguishes_isa_and_kind(self):
        rows = [
            catalog_case("avx2", "generic-name", implementation_kind="generic-simd",
                         implementation_isa="avx2", resolved_backend="avx2"),
            catalog_case("neon", "generic-name", implementation_kind="generic-simd",
                         implementation_isa="neon"),
            catalog_case("oracle", "generic-name", implementation_kind="reference"),
        ]
        group, = alternative_groups(rows)
        self.assertEqual(
            [(row["implementation_kind"], row["implementation_isa"]) for row in group["alternatives"]],
            [("generic-simd", "avx2"), ("generic-simd", "neon"), ("reference", None)],
        )
        self.assertIn("generic-simd (avx2)", text_alternatives(group))

    def test_cli_discovers_siblings_before_filtering(self):
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        rows = [catalog_case("target", "neon-dot"), catalog_case("reference", "reference.scalar")]
        args = ["kernel-suite.py", "list", "--alternatives", "--suite", "splot_recon",
                "--exact", "--case", "target", "--json"]

        def discover(binary, suite, test, env, root, mode):
            self.assertEqual(suite, "splot_recon")
            self.assertEqual(env["SPLOT_KERNEL"], "")
            self.assertNotIn("SPLOT_KERNEL_EXACT", env)
            self.assertEqual(mode, "list")
            return rows

        cargo = json.dumps({
            "reason": "compiler-artifact", "executable": "recon-test",
            "profile": {"test": True}, "target": {"name": "splot_recon"},
        })
        stream = io.StringIO()
        with (patch.object(sys, "argv", args), patch("subprocess.check_output", return_value=cargo),
              patch.dict(main.__globals__, run_suite=discover), contextlib.redirect_stdout(stream)):
            main()
        group = json.loads(stream.getvalue())
        self.assertEqual([row["selector"] for row in group["alternatives"]], ["target", "reference"])

    def test_implementation_listing_includes_singletons_and_counts_selectors(self):
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        args = ["kernel-suite.py", "list", "--implementations", "--suite", "splot_recon",
                "--case", "family/", "--json"]
        rows = [
            catalog_case("family/dispatch", "vector", production_dispatch=True,
                         implementation_kind="generic-simd", implementation_isa="neon"),
            catalog_case("family/shape2", "vector", implementation_kind="generic-simd", implementation_isa="neon"),
            catalog_case("family/shape1", "vector", implementation_kind="generic-simd", implementation_isa="neon"),
            catalog_case("family/reference", "scalar", implementation_kind="reference"),
            catalog_case("family/reset", "reset", implementation_kind="control"),
            catalog_case("family/unverified", "unverified", descriptor={"version": 1}),
            catalog_case("outside", "outside", implementation_kind="scalar"),
        ]
        output = io.StringIO()
        with (patch.object(sys, "argv", args), patch("subprocess.check_output"),
              patch.dict(main.__globals__, run_suite=lambda *_: rows,
                         executables=lambda _, suites: dict.fromkeys(suites, "test")),
              contextlib.redirect_stdout(output)):
            main()
        by_id = {row["implementation"]: row for row in map(json.loads, output.getvalue().splitlines())}
        self.assertEqual(set(by_id), {"scalar", "vector"})
        self.assertEqual(by_id["scalar"]["case_count"], 1)
        self.assertEqual(by_id["vector"], {
            "suite": "splot_recon", "selector": "family/shape1", "requested_policy": "auto",
            "implementation": "vector", "implementation_kind": "generic-simd",
            "implementation_isa": "neon", "production_dispatch": False, "case_count": 3,
        })

    def test_implementation_filter_lists_each_matching_case_live_and_offline(self):
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        body = "subpel.byte.neon.sdot"
        rows = [
            catalog_case("put/16x16", body), catalog_case("compound/16x16", body),
            catalog_case("put/16x8", body), catalog_case("other/16x16", body + ".extra"),
            catalog_case("other-suite/16x16", body, suite="splot_core"),
        ]

        def discover(binary, suite, test, env, root, mode):
            return [r for r in rows if r["suite"] == suite and env["SPLOT_KERNEL"] in r["selector"]]

        for offline in (False, True):
            with self.subTest(offline=offline):
                args = ["kernel-suite.py", "list", "--implementation", body, "--suite", "splot_recon",
                        "--case", "16x16", "--json"]
                if offline:
                    args.extend(["--catalog", "cases.json"])
                output = io.StringIO()
                with (patch.object(sys, "argv", args), patch("subprocess.check_output"),
                      patch.dict(main.__globals__, run_suite=discover,
                                 executables=lambda _, suites: dict.fromkeys(suites, "test")),
                      patch("kernel_catalog.read_catalogs", return_value=[dict(r, producer={}) for r in rows]),
                      contextlib.redirect_stdout(output)):
                    main()
                records = list(map(json.loads, output.getvalue().splitlines()))
                self.assertEqual([(r["case"] if offline else r)["selector"] for r in records],
                                 ["put/16x16", "compound/16x16"])

    def test_group_verification_rejects_a_source_change_after_listing(self):
        main = runpy.run_path(str(ROOT / "scripts/kernel-suite.py"))["main"]
        args = ["kernel-suite.py", "verify", "--suite", "splot_recon", "--case", "target"]

        def discover(binary, suite, test, env, root, mode, *, exact_test=False):
            if mode == "list":
                return [catalog_case("target", "neon-dot", implementation_kind="native-simd")]
            self.assertTrue(exact_test)
            return [catalog_case("target", "neon-dot", mode=mode, implementation_kind="generic-simd")]

        with (patch.object(sys, "argv", args), patch("subprocess.check_output"),
              patch.dict(main.__globals__, run_suite=discover,
                         executables=lambda *_: {"splot_recon": "recon-test"}),
              self.assertRaisesRegex(SystemExit, "implementation_kind.*changed after list")):
            main()


if __name__ == "__main__":
    unittest.main()
