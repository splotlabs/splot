# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import unittest

from kernel_records import exact_record, records
from kernel_selection import text_row


class KernelRecords(unittest.TestCase):
    legacy = "SPLOT_KERNEL_RECORD\tsplot_decode\tdemo\t\t\t\tunknown\tunknown\tunknown\t\tlist\t"
    fixture = (
        'SPLOT_KERNEL_RECORD\tsplot_decode\tgdf/target\tgdf/v1\t{"version":1,"parity":true}'
        '\tfnv1a64:0123456789abcdef\tavx512\tavx512\tavx2-inlane\ttrue'
    )

    def test_backend_from_a_different_test_supplies_no_implementation_evidence(self):
        stdout = f"test other ... backend neon\nok\ntest actual ... {self.legacy}\nok\n"
        row = exact_record(stdout, "demo", "splot_decode", "actual")
        self.assertEqual(row["implementation"], "unknown")
        self.assertIsNone(row["production_dispatch"])
        self.assertIsNone(row["workload_id"])
        with self.assertRaisesRegex(SystemExit, "Unexpected libtest record"):
            exact_record(stdout, "demo", test="other")

    def test_requires_one_exact_case_in_the_requested_suite(self):
        stdout = f"test actual ... {self.legacy}\nok"
        for text, selector, suite, message in (
            (stdout, "demo", "splot_core", "Unexpected kernel identity"),
            (stdout, "dem", "splot_decode", "one exact kernel selector"),
            ("running 0 tests", "demo", "splot_decode", "one exact kernel selector"),
            (stdout + "\ntest another ... " + self.legacy, "demo", "splot_decode", "Duplicate"),
            (stdout + "\n" + self.legacy, "demo", "splot_decode", "Unexpected libtest record"),
        ):
            with self.subTest(message=message), self.assertRaisesRegex(SystemExit, message):
                exact_record(text, selector, suite)

    def test_elapsed_batches_keep_execution_order_and_integer_nanoseconds(self):
        times = [35, 91, 22, 89, 39, 67, 45, 99, 60]
        (row,) = records(f"test timing ... {self.fixture}\ttime\t8\t{times}\nok")
        self.assertEqual(row["resolved_backend"], "avx512")
        self.assertEqual(row["implementation"], "avx2-inlane")
        self.assertTrue(row["production_dispatch"])
        self.assertEqual(row["batch_ns"], times)
        self.assertEqual(row["calls_per_batch"], 8)
        with self.assertRaisesRegex(SystemExit, "Invalid elapsed batch times"):
            records(f"test timing ... {self.fixture}\ttime\t8\t[10]")

    def test_source_protocol_keeps_the_body_separate_from_the_resolved_backend(self):
        for kind, isa in [
            ("generic-simd", "avx512"), ("native-simd", "avx2"), ("packed", ""),
            ("scalar", ""), ("reference", ""), ("control", ""), ("composite", ""), ("unknown", ""),
        ]:
            with self.subTest(kind=kind, isa=isa):
                line = self.fixture.replace("SPLOT_KERNEL_RECORD", "SPLOT_KERNEL_RECORD_V2")
                row, = records(f"test timing ... {line}\t{kind}\t{isa}\tlist\t")
                self.assertEqual(row["implementation_kind"], kind)
                self.assertEqual(row["implementation_isa"], isa or None)
                self.assertEqual(row["resolved_backend"], "avx512")
                summary = f"{kind} ({isa})" if isa else kind
                self.assertEqual(text_row(row), f"splot_decode\tgdf/target\tavx2-inlane\t{summary}")

    def test_older_binary_does_not_infer_a_source_from_its_name_or_backend(self):
        row, = records(f"test timing ... {self.fixture}\tverify\t")
        self.assertEqual(row["implementation_kind"], "unknown")
        self.assertIsNone(row["implementation_isa"])

    def test_rejects_malformed_and_unregistered_source_records(self):
        line = self.fixture.replace("SPLOT_KERNEL_RECORD", "SPLOT_KERNEL_RECORD_V2")
        for fields, reason in [
            ("verify\t", "Incomplete kernel source record"),
            ("unknown-kind\t\tverify\t", "Invalid kernel implementation kind"),
            ("generic-simd\tunknown\tverify\t", "requires its instruction set"),
            ("native-simd\t\tverify\t", "requires its instruction set"),
            ("control\tneon\tverify\t", "Unexpected instruction set"),
        ]:
            with self.subTest(fields=fields), self.assertRaisesRegex(SystemExit, reason):
                records(f"test timing ... {line}\t{fields}")
        no_fixture = self.legacy.replace("SPLOT_KERNEL_RECORD", "SPLOT_KERNEL_RECORD_V2")
        with self.assertRaisesRegex(SystemExit, "Incomplete fixture contract"):
            records("test timing ... " + no_fixture.replace("list\t", "scalar\t\tlist\t"))

    def test_preflight_requires_a_converted_case_with_parity_checks(self):
        for line in (self.legacy.replace("list", "verify"),
                     self.fixture.replace('"parity":true', '"parity":false') + "\tverify\t"):
            with self.assertRaisesRegex(SystemExit, "no parity check"):
                records("test preflight ... " + line)
