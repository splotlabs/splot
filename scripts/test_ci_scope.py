# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

from pathlib import Path
import unittest

import ci_scope

REPO_ROOT = Path(__file__).resolve().parent.parent


class CiScopeTest(unittest.TestCase):
    def test_push_runs_everything(self):
        scope = ci_scope.compute_scope(REPO_ROOT, "push", None)
        for flag in (
            "workspace-tests",
            "decode",
            "cli",
            "encode",
            "capi",
            "coverage",
            "clippy-arm",
            "ewouth",
            "encoder-avm-clips",
            "release-cli",
            "perf",
            "bd-rate",
            "fuzz",
            "supply-chain",
        ):
            self.assertTrue(scope[flag], flag)
        self.assertEqual(scope["arm-suites"], ["recon-decode", "encode-kernels"])
        self.assertEqual(len(scope["generic-x86-checks"]), 3)
        self.assertEqual(len(scope["fuzz-groups"]), 4)

    def test_encode_only_pr_skips_unrelated_decoder_capi_and_non_encode_fuzz(self):
        scope = ci_scope.compute_scope(
            REPO_ROOT, "pull_request", ["crates/splot-encode/src/rate_control.rs"]
        )
        self.assertTrue(scope["encode"])
        self.assertTrue(scope["cli"])
        self.assertTrue(scope["release-cli"])
        self.assertTrue(scope["encoder-avm-clips"])
        self.assertTrue(scope["perf"])
        self.assertTrue(scope["bd-rate"])
        self.assertTrue(scope["clippy-arm"])
        self.assertEqual(scope["arm-suites"], ["encode-kernels"])
        self.assertEqual(scope["generic-x86-checks"], [ci_scope.GENERIC_X86_CLIPPY])
        self.assertEqual([g["features"] for g in scope["fuzz-groups"]], ["encode"])

        for skipped in ("workspace-tests", "decode", "capi", "coverage", "ewouth", "supply-chain"):
            self.assertFalse(scope[skipped], skipped)

    def test_recon_change_propagates_to_decode_encode_capi_and_fuzz(self):
        scope = ci_scope.compute_scope(
            REPO_ROOT, "pull_request", ["crates/splot-recon/src/wienerns_chroma_filter.rs"]
        )
        for flag in (
            "workspace-tests",
            "decode",
            "encode",
            "cli",
            "capi",
            "ewouth",
            "encoder-avm-clips",
            "release-cli",
            "perf",
            "bd-rate",
        ):
            self.assertTrue(scope[flag], flag)
        self.assertFalse(scope["coverage"])
        self.assertEqual(scope["arm-suites"], ["recon-decode", "encode-kernels"])
        self.assertEqual(len(scope["generic-x86-checks"]), 3)
        self.assertEqual(
            {g["features"] for g in scope["fuzz-groups"]},
            {"recon", "decode", "encode"},
        )

    def test_docs_only_pr_skips_all_build_and_codec_jobs(self):
        scope = ci_scope.compute_scope(REPO_ROOT, "pull_request", ["docs/TESTING.md"])
        for flag in (
            "workspace-tests",
            "decode",
            "cli",
            "encode",
            "capi",
            "coverage",
            "clippy-arm",
            "ewouth",
            "encoder-avm-clips",
            "release-cli",
            "perf",
            "bd-rate",
            "fuzz",
            "supply-chain",
        ):
            self.assertFalse(scope[flag], flag)
        self.assertEqual(scope["arm-suites"], [])
        self.assertEqual(scope["generic-x86-checks"], [])

    def test_capi_only_pr_only_runs_capi_and_workspace_checks(self):
        scope = ci_scope.compute_scope(REPO_ROOT, "pull_request", ["crates/splot-capi/src/lib.rs"])
        self.assertTrue(scope["capi"])
        self.assertTrue(scope["workspace-tests"])
        self.assertTrue(scope["clippy-arm"])
        self.assertFalse(scope["decode"])
        self.assertFalse(scope["encode"])
        self.assertFalse(scope["release-cli"])
        self.assertFalse(scope["bd-rate"])
        self.assertFalse(scope["fuzz"])

    def test_single_fuzz_target_edit_only_runs_its_group(self):
        scope = ci_scope.compute_scope(
            REPO_ROOT, "pull_request", ["fuzz/fuzz_targets/parse_obu.rs"]
        )
        self.assertTrue(scope["fuzz"])
        self.assertEqual([g["features"] for g in scope["fuzz-groups"]], ["core,validate"])
        self.assertFalse(scope["release-cli"])
        self.assertFalse(scope["encode"])

    def test_bd_rate_xtask_edit_triggers_bd_rate_and_workspace_tests(self):
        scope = ci_scope.compute_scope(REPO_ROOT, "pull_request", ["xtask/src/bd_rate.rs"])
        self.assertTrue(scope["workspace-tests"])
        self.assertTrue(scope["bd-rate"])
        self.assertTrue(scope["release-cli"])
        self.assertFalse(scope["decode"])
        self.assertFalse(scope["encode"])
        self.assertFalse(scope["fuzz"])

    def test_binary_size_xtask_edit_triggers_capi_and_release_cli(self):
        scope = ci_scope.compute_scope(REPO_ROOT, "pull_request", ["xtask/src/binary_size.rs"])
        self.assertTrue(scope["workspace-tests"])
        self.assertTrue(scope["capi"])
        self.assertTrue(scope["release-cli"])
        self.assertFalse(scope["decode"])
        self.assertFalse(scope["encode"])
        self.assertFalse(scope["bd-rate"])
        self.assertFalse(scope["fuzz"])

    def test_unknown_file_fails_open_to_full_ci(self):
        scope = ci_scope.compute_scope(REPO_ROOT, "pull_request", ["mystery-top-level.txt"])
        self.assertTrue(scope["decode"])
        self.assertTrue(scope["encode"])
        self.assertTrue(scope["bd-rate"])
        self.assertEqual(len(scope["fuzz-groups"]), 4)

    def test_draft_release_plz_pr_skips_heavy_matrix_until_ready(self):
        draft_scope = ci_scope.compute_scope(
            REPO_ROOT,
            "pull_request",
            ["Cargo.toml", "Cargo.lock", "CHANGELOG.md"],
            draft=True,
            head_ref="release-plz-2026-12-27T20-58-39Z",
        )
        self.assertFalse(draft_scope["decode"])
        self.assertFalse(draft_scope["encode"])
        self.assertFalse(draft_scope["release-cli"])
        self.assertEqual(draft_scope["arm-suites"], [])
        self.assertEqual(draft_scope["generic-x86-checks"], [])

        ready_scope = ci_scope.compute_scope(
            REPO_ROOT,
            "pull_request",
            ["Cargo.toml", "Cargo.lock", "CHANGELOG.md"],
            draft=False,
            head_ref="release-plz-2026-12-27T20-58-39Z",
        )
        self.assertTrue(ready_scope["decode"])
        self.assertTrue(ready_scope["encode"])
        self.assertTrue(ready_scope["release-cli"])


if __name__ == "__main__":
    unittest.main()
