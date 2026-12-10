# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

from pathlib import Path
import unittest
from unittest.mock import patch

from kernel_trace import bins, comparable_build, rank


class GdfRankingTests(unittest.TestCase):
    def setUp(self):
        self.row = dict(operation="gdf-sym-rows", bit_depth=8, width=16, height=2, source_stride=288,
                        output_stride=64, plane_stride=1984, classes="mixed", implementation="gdf.inlane.avx2",
                        path="clipped", fallback=False, ref_dst_idx=0, qp_idx=1, pix_scale=4, calls=25)
        self.trace = dict(version=1, revision="a" * 40, host={}, stream_sha256="b" * 64,
                          window={"input": "entire-file", "frames": 5}, ordinary_null_wall_ns=[500, 600, 700],
                          histogram={"version": 1, "dropped_calls": 2, "rows": [self.row]})
        self.case = dict(case="full", descriptor={k: self.row[k] for k in (
            "bit_depth", "classes", "ref_dst_idx", "qp_idx", "pix_scale",
        )}, target_implementation="gdf.inlane.avx2", target_path="clipped", verdict="gain",
                         before_ns_call=10, after_ns_call=7)

    def test_disjoint_bins_signed_savings_and_unmapped_denominator(self):
        self.trace["histogram"]["rows"] += [
            {**self.row, "output_stride": 128, "calls": 5},
            {**self.row, "width": 8, "fallback": True, "calls": 15},
            {**self.row, "path": "linear", "calls": 20},
            {**self.row, "classes": "uniform", "calls": 10},
            {**self.row, "qp_idx": 2, "calls": 8},
        ]
        loss = {**self.case, "target_path": "linear", "case": "linear", "after_ns_call": 11, "verdict": "loss"}
        result = rank(self.trace, [loss, self.case])
        rows = result["ranking"]
        self.assertEqual([(r["case"], r["estimated_saving_ns_frame"]) for r in rows], [("full", 18), ("linear", -4)])
        self.assertEqual(result["estimated_saving_ns_frame"], 14)
        self.assertEqual(result["total_row_calls"], 85)
        self.assertEqual(result["mapped_fraction"], 50 / 85)
        self.assertEqual(result["unmapped_calls"], {"dropped": 2, "no_verified_fixture": 18, "narrow_fallback": 15})
        self.assertEqual(result["ordinary_null_wall_ns_frame"], 120)

    def test_controls_have_no_implementation_delta_and_no_coverage_is_unknown(self):
        result = rank(self.trace, [{**self.case, "verdict": "control"}])
        self.assertEqual(result["estimated_saving_ns_frame"], 0)
        self.assertIsNone(rank(self.trace, [])["estimated_saving_ns_frame"])
        self.assertIsNone(rank(self.trace, [{**self.case, "target_implementation": "gdf.fearless.neon"}])
                          ["estimated_saving_ns_frame"])

    def test_inconclusive_timing_keeps_coverage_but_cannot_support_a_total(self):
        result = rank(self.trace, [{**self.case, "verdict": "inconclusive"}])
        self.assertEqual(result["inconclusive_mapped_calls"], result["mapped_calls"])
        self.assertEqual(result["ranking"][0]["estimated_saving_ns_frame"], 15)
        self.assertIsNone(result["estimated_saving_ns_frame"])

    def test_comparison_requires_matching_compiler_flags_but_allows_independent_build_directories(self):
        context = dict.fromkeys(("rustc", "cargo", "profile_settings", "config_sha256", "lock_sha256"))
        def build(target, flags):
            return comparable_build({**context, "environment": {"CARGO_TARGET_DIR": target, "RUSTFLAGS": flags}})
        self.assertEqual(build("/a", "-C target-cpu=native"), build("/b", "-C target-cpu=native"))
        self.assertNotEqual(build("/a", "-C target-cpu=native"), build("/a", "-C target-cpu=x86-64-v3"))

    def test_collect_uses_comparison_path_aliases_for_compiler_environment(self):
        from kernel_trace import build_context
        context = dict.fromkeys(("rustc", "cargo", "profile_settings", "config_sha256", "lock_sha256"))
        context["environment"] = {"RUSTC_WRAPPER": str(Path.home() / ".cargo/bin/sccache")}
        with patch("kernel_trace.cache_context", return_value=(None, context, False)):
            self.assertEqual(build_context("a" * 40)["compiler_environment"]["RUSTC_WRAPPER"],
                             "$HOME/.cargo/bin/sccache")

    def test_rejects_overlapping_measurements_and_duplicate_or_invalid_trace_bins(self):
        with self.assertRaisesRegex(ValueError, "Ambiguous"):
            rank(self.trace, [self.case, self.case])
        histogram = self.trace["histogram"]
        for invalid in [{**self.row, "calls": -1}, {**self.row, "fallback": True}, {**self.row, "calls": 1}]:
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, "Invalid or duplicate"):
                bins({**histogram, "rows": [self.row, invalid]})
