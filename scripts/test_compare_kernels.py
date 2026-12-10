# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import copy
import importlib.util
from pathlib import Path
import unittest

from kernel_stats import CPU_UNIT, MAX_CALLS, SIDES, comparable, fixed_value, order, summarize


spec = importlib.util.spec_from_file_location("compare_kernels", Path(__file__).with_name("compare-kernels.py"))
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


def observations(values, pairs=6, repeats=2):
    rows = []
    for repeat in range(repeats):
        for pair in range(pairs):
            for pos, side in enumerate(order(pair, True), 1):
                value = values(repeat, pair, side, pos)
                selector = ("a", "b", "a")[side]
                identity = dict(suite="splot_decode", test="filters::test", selector=selector,
                                workload_id="gdf", input_fingerprint="fnv1a64:0000000000000001",
                                descriptor=dict(version=1, parity=True, seed=42, stride=16, pixels_per_call=32,
                                                blocks_per_call=1),
                                requested_policy="auto", resolved_backend="neon", implementation=selector,
                                production_dispatch=False)
                rows.append(dict(schema_version=1, case="gdf", contract=identity, same_implementation=False,
                                 selector=selector, unit="ns/call", repeat=repeat+1, round=pair+1,
                                 position=pos, side=SIDES[side], value=value, calls=128, batch_ns=[value*128]*9))
    return rows


class PairedTimingTests(unittest.TestCase):
    def stats(self, values, pairs=6, repeats=2):
        return summarize(observations(values, pairs, repeats), True, pairs, repeats)[0]

    def test_gain_loss_and_work_units(self):
        for value, verdict in [(80, "gain"), (120, "loss"), (100, "inconclusive")]:
            result = self.stats(lambda _r, _p, side, _pos: value if side == 1 else 100)
            self.assertEqual(result["verdict"], verdict)
            self.assertAlmostEqual(result["change_pct"], value - 100)
            self.assertEqual(result["rounds"], 12)
            self.assertEqual(result["before_per_block"], 100)
            self.assertEqual(result["after_per_pixel"], value / 32)
            self.assertEqual(result["after_mpx_s"], 32000 / value)

    def test_identical_implementations_are_a_control(self):
        rows = observations(lambda *_: 100)
        for row in rows:
            row["same_implementation"] = True
            row["contract"]["implementation"] = "neon"
        self.assertEqual(summarize(rows, True, 6, 2)[0]["verdict"], "control")

    def test_order_drift_outlier_and_under_sampling(self):
        result = self.stats(lambda _r, _p, _s, pos: 100 + 5 * pos)
        self.assertEqual(result["verdict"], "inconclusive")
        self.assertGreater(result["aa_noise_pct"], 0)
        result = self.stats(lambda r, p, s, _pos: 10 if (r, p, s) == (0, 0, 1) else 100)
        self.assertEqual(result["verdict"], "inconclusive")
        self.assertEqual(result["after_min"], 10)
        self.assertEqual(result["after_p10"], 100)
        result = self.stats(lambda _r, _p, s, _pos: 50 if s == 1 else 100, repeats=1)
        self.assertEqual(result["verdict"], "inconclusive")
        self.assertNotIn("after_p10", result)

    def test_repeat_disagreement_and_noisy_tie(self):
        self.assertEqual(self.stats(lambda r, _p, s, _i: (80, 120)[r] if s == 1 else 100)["verdict"],
                         "inconclusive")
        self.assertEqual(self.stats(lambda _r, _p, s, _i: (100, 98, 103)[s])["verdict"],
                         "inconclusive")

    def test_missing_duplicate_unbalanced_and_inconsistent_raw(self):
        sources = [observations(lambda *_: 100) for _ in range(5)]
        sources[0].pop()
        sources[1].append(sources[1][-1])
        sources[2][-1]["position"] = 1
        sources[3][0]["batch_ns"] = [128] * 9
        sources[4][0]["value"] = float("nan")
        for rows in sources:
            with self.assertRaises(ValueError):
                summarize(rows, True, 6, 2)

    def test_changed_seed_stride_fingerprint_and_state(self):
        source = observations(lambda *_: 100)[0]["contract"]
        for field in ("seed", "stride"):
            changed = copy.deepcopy(source)
            changed["descriptor"][field] += 1
            with self.assertRaisesRegex(ValueError, "descriptor"):
                comparable(source, changed)
        with self.assertRaisesRegex(ValueError, "input_fingerprint"):
            comparable(source, dict(source, input_fingerprint="fnv1a64:0000000000000002"))
        rows = observations(lambda *_: 100)
        rows[-1]["contract"]["implementation"] = "different"
        with self.assertRaisesRegex(ValueError, "identity"):
            summarize(rows, True, 6, 2)

    def test_fixed_work_order_floor_and_limits(self):
        executed = []
        def measure(n):
            executed.append(n)
            return 500 + n * 100_000_000

        for reverse in (True, False):
            totals = runner.fixed_pair(measure, 2, reverse)
            self.assertEqual(executed[-2:], [4, 2] if reverse else [2, 4])
            self.assertEqual(fixed_value(totals["N"], totals["2N"], 2, CPU_UNIT), 100_000_000)
        for n in (0, MAX_CALLS + 1):
            with self.assertRaises(ValueError):
                runner.fixed_pair(measure, n, False)
        for n, twice in [(2, 1), (10_000_000, 20_000_000)]:
            with self.assertRaises(ValueError):
                fixed_value(n, twice, 2, CPU_UNIT)

    def test_calibration_selects_common_count_for_fastest_side(self):
        class Fixture:
            def __init__(self, value):
                self.value = value
            def total(self, n, _counter):
                return 100 + n * self.value

        count = runner.calibrate([Fixture(200_000), Fixture(80_000)], 1)
        self.assertGreaterEqual(count * 80_000, 125_000_000)
        with self.assertRaisesRegex(ValueError, "u32"):
            runner.calibrate([Fixture(0)], MAX_CALLS)

    def test_legacy_backend_belongs_to_measured_test(self):
        f = runner.Fixture(Path("binary"), "filter", "job", "neon", False, {})
        sections = ("test first ... backend neon\nok\n"
                    "test second ... backend avx2\njob\t100.33 ns/call\t[90, 110]\t64 calls/batch\nok")
        with self.assertRaisesRegex(ValueError, "backend"):
            f.legacy(sections)
        f.backend = "avx2"
        self.assertEqual(f.legacy(sections)["job"]["calls"], 64)


if __name__ == "__main__":
    unittest.main()
