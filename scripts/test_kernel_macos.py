# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import kernel_macos as macos


PREFLIGHT = {"status": "ok", "qualification_scope": "comparison"}


class MacosCounters(unittest.TestCase):
    def totals(self, output):
        events = macos.parse_time(output)
        status, reason = macos.event_summary(events)
        return dict(method=macos.METHOD, scope="process", status=status, reason=reason, events=events)

    def test_matched_estimates(self):
        first = self.totals("        9301101  instructions retired\n        7211020  cycles elapsed\n")
        second = self.totals("       17301101  instructions retired\n       11211020  cycles elapsed\n")
        self.assertEqual(macos.counter_delta(first, second, 100000),
                         dict(status="ok", reason="", instructions_per_call=80, cycles_per_call=40, ipc=2))

    def test_missing_field_keeps_the_other_estimate(self):
        first = self.totals("    50 instructions retired\n")
        second = self.totals("   100 instructions retired\n")
        result = macos.counter_delta(first, second, 10)
        self.assertEqual(result["status"], "unavailable")
        self.assertEqual(result["instructions_per_call"], 5)
        self.assertNotIn("ipc", result)
        self.assertIn("cycles", result["reason"])

    def test_malformed_fields(self):
        for field in ("invalid", "", "0", "-1", "12,345", "18446744073709551616", "１２"):
            with self.subTest(field=field):
                result = self.totals(f"{field} cycles elapsed\n3 instructions retired\n")
                self.assertEqual(result["status"], "invalid")
                self.assertIsNone(result["events"]["cycles"]["count"])
        result = self.totals("5 cycles elapsed\n6 cycles elapsed\n")
        self.assertEqual(result["events"]["cycles"]["status"], "invalid")

    def test_incompatible_or_nonpositive_delta_has_no_ipc(self):
        first = self.totals("10 cycles elapsed\n10 instructions retired\n")
        second = self.totals("9 cycles elapsed\n20 instructions retired\n")
        for record in (second, dict(second, scope="system")):
            result = macos.counter_delta(first, record, 10)
            self.assertEqual(result["status"], "invalid")
            self.assertNotIn("ipc", result)

    def test_bad_call_counts(self):
        for calls in (0, -1, 2**31):
            self.assertEqual(macos.counter_delta({}, {}, calls)["status"], "invalid")

    @patch.object(macos.subprocess, "run")
    def test_wrap_prebuilt_child(self, run):
        def capture(command, **options):
            self.assertEqual(command[:3], ["/usr/bin/time", "-l", "-o"])
            self.assertEqual(command[4:], ["/build/runner", "--ignored"])
            self.assertEqual(options["env"]["LC_ALL"], "C")
            Path(command[3]).write_text("5 cycles elapsed\n3 instructions retired\n", encoding="utf-8")
            return subprocess.CompletedProcess(command, 0, "fixed work", "child diagnostic")

        run.side_effect = capture
        process, record = macos.collect(["/build/runner", "--ignored"], {"LC_ALL": "pl_PL.UTF-8"},
                                        PREFLIGHT, None)
        self.assertEqual(process.stderr, "child diagnostic")
        self.assertEqual(record["raw"], "5 cycles elapsed\n3 instructions retired\n")
        self.assertEqual(record["status"], "ok")

    @patch.object(macos.subprocess, "run")
    def test_failed_or_unavailable_tool(self, run):
        run.return_value = subprocess.CompletedProcess([], 1, "", "tool error")
        process, record = macos.collect(["/build/runner"], {}, PREFLIGHT, None)
        self.assertIsNone(process)
        self.assertEqual(record["status"], "invalid")
        self.assertEqual(record["diagnostic"], "tool error")
        run.side_effect = FileNotFoundError(2, "No such file")
        process, record = macos.collect(["/build/runner"], {}, PREFLIGHT, None)
        self.assertIsNone(process)
        self.assertEqual(record["status"], "unavailable")

    @patch.object(macos.subprocess, "run")
    def test_report_child_failure(self, run):
        run.return_value = subprocess.CompletedProcess([], 101, "test fixture ... FAILED", "panic")
        process, record = macos.collect(["/build/runner"], {}, PREFLIGHT, None)
        self.assertEqual(process.returncode, 101)
        self.assertEqual(record["status"], "invalid")
        self.assertIn("test child", record["reason"])

    @patch.object(macos.subprocess, "run")
    def test_keep_completed_child_when_report_is_unreadable(self, run):
        def capture(command, **_options):
            Path(command[3]).mkdir()
            return run.return_value

        run.side_effect = capture
        for returncode, output in ((0, "fixed work"), (101, "test fixture ... FAILED")):
            with self.subTest(returncode=returncode):
                result = subprocess.CompletedProcess([], returncode, output, "child diagnostic")
                run.return_value = result
                process, record = macos.collect(["/build/runner"], {}, PREFLIGHT, None)
                self.assertIs(process, result)
                self.assertEqual(record["status"], "unavailable")
                self.assertEqual(record["diagnostic"], "child diagnostic")
                self.assertIn("report", record["reason"])


class MacosPreflight(unittest.TestCase):
    def setUp(self):
        self.host = dict(chip="Apple M2 Max", process_arch="arm64", translated=False,
                         qualification_scope="comparison",
                         binary_architectures={"before": "arm64", "after": "arm64"},
                         host_features={"neon": True, "dotprod": None, "i8mm": False})

    def test_optional_features_do_not_block_common_neon_cases(self):
        self.assertEqual(macos.qualification_reasons(self.host), [])

    def test_reject_translated_execution(self):
        reasons = macos.qualification_reasons(dict(self.host, process_arch="x86_64", translated=True))
        self.assertEqual(reasons, ["Run the comparison from a native arm64 process."])

    def test_reject_other_chips_missing_neon_and_unsupported_binaries(self):
        host = dict(self.host, chip="Apple M3 Max", host_features={"neon": None},
                    binary_architectures={"before": "x86_64", "after": None})
        self.assertEqual(len(macos.qualification_reasons(host)), 4)

    @patch.object(macos.subprocess, "run")
    def test_host_preflight_does_not_qualify_binaries(self, run):
        host = dict(self.host, qualification_scope="host", binary_architectures={})
        self.assertEqual(macos.qualification_reasons(host), [])
        self.assertEqual(len(macos.qualification_reasons(dict(host, qualification_scope="comparison"))), 2)
        process, record = macos.collect(["/build/runner"], {}, dict(host, status="ok"), None)
        self.assertIsNone(process)
        self.assertEqual(record["status"], "unavailable")
        run.assert_not_called()

    @patch.object(macos.platform, "system", return_value="Linux")
    def test_skip_non_macos_host(self, _system):
        self.assertEqual(macos.preflight({})["status"], "unavailable")
