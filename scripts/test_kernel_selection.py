# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

from pathlib import Path
import unittest

from kernel_selection import Case, select_rows, selection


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

        with self.assertRaisesRegex(SystemExit, "changed after verification"):
            list(select_rows([case], "time", read))
        with self.assertRaisesRegex(SystemExit, "Check its parity fixture"):
            list(select_rows([case], "list", lambda c, mode: [{**read(c, mode)[0], "descriptor": {}}]))


if __name__ == "__main__":
    unittest.main()
