# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import copy
from contextlib import redirect_stdout
import io
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from kernel_stats import CPU_UNIT, MAX_CALLS, SIDES, comparable, fixed_value, order, same_implementation, summarize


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
                                production_dispatch=False, implementation_kind="native-simd",
                                implementation_isa="neon")
                rows.append(dict(schema_version=1, case="gdf", contract=identity, same_implementation=False,
                                 selector=selector, unit="ns/call", repeat=repeat+1, round=pair+1,
                                 position=pos, side=SIDES[side], value=value, calls=128, batch_ns=[value*128]*9))
    return rows


class PairedTimingTests(unittest.TestCase):
    def stats(self, values, pairs=6, repeats=2):
        return summarize(observations(values, pairs, repeats), True, pairs, repeats)[0]

    def test_control_rounds_cover_all_six_orders(self):
        expected = {(0, 1, 2), (1, 2, 0), (2, 0, 1), (2, 1, 0), (0, 2, 1), (1, 0, 2)}
        self.assertEqual({order(i, True) for i in range(6)}, expected)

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

    def test_source_changes_distinguish_implementations_on_one_backend(self):
        old = observations(lambda *_: 100)[0]["contract"]
        del old["implementation_kind"], old["implementation_isa"]
        unknown = dict(old, implementation_kind="unknown", implementation_isa=None)
        self.assertTrue(same_implementation(old, unknown))
        native = dict(old, implementation_kind="native-simd", implementation_isa="avx2")
        generic = dict(native, implementation_kind="generic-simd")
        for other in (generic, dict(native, implementation_isa="sse2"), unknown):
            comparable(native, other)
            self.assertFalse(same_implementation(native, other))
        self.assertTrue(same_implementation(native, native.copy()))

    def test_direct_paeth_body_is_a_control_across_policies(self):
        workload = "wide/paeth_u8/32x8"
        before = dict(suite="splot_recon", test="wide_kernels::catalog::kernel_timing_registered_wide",
                      selector=workload + "/generic", workload_id=workload,
                      descriptor=dict(version=1, parity=True, sample_type="u8", bit_depth=8, shape=[32, 8],
                                      destination_stride=35, destination_offset=1, destination_length=282,
                                      guard=255, pixels_per_call=256),
                      input_fingerprint="fnv1a64:fd408a7f9cf22382", requested_policy="avx2", resolved_backend="avx2",
                      implementation="wide.paeth_u8.generic.avx2", implementation_kind="generic-simd",
                      implementation_isa="avx2", production_dispatch=False)
        after = dict(before, requested_policy="avx512", resolved_backend="avx512")
        same = same_implementation(before, after)
        rows = observations(lambda _r, _p, side, _pos: (100, 80, 100)[side])
        for row in rows:
            contract = after if row["side"] == "after" else before
            row.update(case=workload, selector=contract["selector"], contract=contract, same_implementation=same)
        self.assertEqual(summarize(rows, True, 6, 2)[0]["verdict"], "control")

    def test_policy_change_requires_a_bound_simd_body(self):
        before = dict(observations(lambda *_: 100)[0]["contract"], requested_policy="avx2",
                      resolved_backend="avx2", implementation_isa="avx2")
        for fields, expected in (
            ({"implementation_kind": "native-simd"}, True),
            ({"production_dispatch": True}, False),
            ({"implementation_kind": "composite", "implementation_isa": None}, False),
            ({"implementation_kind": "unknown", "implementation_isa": None}, False),
        ):
            with self.subTest(fields=fields):
                identity = dict(before, **fields)
                after = dict(identity, requested_policy="avx512", resolved_backend="avx512")
                self.assertEqual(same_implementation(identity, after), expected)

    def test_unknown_source_limits_verdict_to_same_named_operation(self):
        for baseline, candidate, verdict in (
            ("operation", "operation", "gain"),
            ("operation", "other", "inconclusive"),
            ("unknown", "operation", "inconclusive"),
        ):
            with self.subTest(baseline=baseline, candidate=candidate):
                rows = observations(lambda _r, _p, side, _pos: (100, 80, 100)[side])
                for row in rows:
                    identity = row["contract"]
                    if row["side"] == "after":
                        identity["implementation"] = candidate
                    else:
                        identity["implementation"] = baseline
                        del identity["implementation_kind"], identity["implementation_isa"]
                result, = summarize(rows, True, 6, 2)
                self.assertEqual(result["verdict"], verdict)
                if verdict == "gain":
                    self.assertIn("measured operation", result["reason"])

    def test_control_implementations_cannot_earn_a_gain(self):
        for fields in ({"implementation_kind": "control", "implementation_isa": None},
                       {"implementation": "copy-only", "implementation_kind": "unknown",
                        "implementation_isa": None}):
            with self.subTest(fields=fields):
                rows = observations(lambda _r, _p, side, _pos: (100, 80, 100)[side])
                for row in rows:
                    if row["side"] == "after":
                        row["contract"].update(fields)
                result, = summarize(rows, True, 6, 2)
                self.assertEqual(result["verdict"], "control")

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

    def test_malformed_contract_cannot_earn_a_verdict(self):
        for key, value in (("version", True), ("input_fingerprint", "unknown")):
            rows = observations(lambda _r, _p, s, _i: (100, 80, 100)[s])
            for row in rows:
                target = row["contract"]["descriptor"] if key == "version" else row["contract"]
                target[key] = value
            with self.assertRaisesRegex(ValueError, "fixture contract"):
                summarize(rows, True, 6, 2)

    def test_saved_status_cannot_turn_multiplexed_events_into_a_valid_count(self):
        import kernel_linux

        def count(n):
            raw = "".join(f"{n};;cpu_core/{event}/u;100000;50.00\n" for event in ("cycles", "instructions"))
            totals = kernel_linux.parse_perf(raw, "cpu_core")
            self.assertEqual(totals["status"], "invalid")
            totals.update(status="ok")
            return totals

        rows = observations(lambda *_: 100)
        n, twice = count(100), count(200)
        for row in rows:
            row["hardware"] = {"order": ["N", "2N"], "calls": 100, "N": n, "2N": twice,
                               "delta": kernel_linux.counter_delta(n, twice, 100)}
        with self.assertRaisesRegex(ValueError, "status differ"):
            summarize(rows, True, 6, 2)

    def test_partial_counters_preserve_available_metric_and_validate_the_raw_output(self):
        import kernel_macos

        def count(n):
            raw = f"{n * 100} instructions retired"
            events = kernel_macos.parse_time(raw)
            status, reason = kernel_macos.event_summary(events)
            return dict(method=kernel_macos.METHOD, scope="process", raw=raw, events=events,
                        status=status, reason=reason)

        rows = observations(lambda *_: 100)
        for row in rows:
            n, twice = count(100), count(200)
            row["hardware"] = {"N": n, "2N": twice, "order": ["2N", "N"], "calls": 100,
                               "delta": kernel_macos.counter_delta(n, twice, 100)}
        counters = summarize(rows, True, 6, 2)[0]["hardware"]
        self.assertEqual(counters["status"], "unavailable")
        self.assertEqual(counters["instructions_per_call"]["before"], 100)
        self.assertNotIn("ipc", counters)
        cpu_rows = copy.deepcopy(rows)
        for row in cpu_rows:
            row.update(unit=CPU_UNIT, calls=128, total_N=200_000_000, total_2N=328_000_000,
                       fixed_order=["N", "2N"], value=1_000_000)
        with self.assertRaisesRegex(ValueError, "same fixed call count"):
            summarize(cpu_rows, True, 6, 2)
        rows[0]["hardware"]["N"]["raw"] = "5000 instructions retired"
        with self.assertRaisesRegex(ValueError, "counter output"):
            summarize(rows, True, 6, 2)

    def test_legacy_backend_belongs_to_measured_test(self):
        f = runner.Fixture(Path("binary"), "filter", "job", "neon", False, {})
        sections = ("test first ... backend neon\nok\n"
                    "test second ... backend avx2\njob\t100.33 ns/call\t[90, 110]\t64 calls/batch\nok")
        with self.assertRaisesRegex(ValueError, "backend"):
            f.legacy(sections)
        f.backend = "avx2"
        self.assertEqual(f.legacy(sections)["job"]["calls"], 64)


    def test_legacy_revision_wall_records_only_the_exact_label(self):
        exact = runner.Fixture(Path("binary"), "filter", "job", "auto", False, {}, legacy_exact=True)
        direct = runner.Fixture(Path("binary"), "filter", "job", None, False, {})
        output = ("job\t100.33 ns/call\t[90, 110]\t64 calls/batch\n"
                  "job/flat\t200.00 ns/call\t[190, 210]\t64 calls/batch\n")
        self.assertEqual(set(exact.legacy(output)), {"job"})
        self.assertEqual(set(direct.legacy(output)), {"job", "job/flat"})
        self.assertEqual(exact.env["SPLOT_KERNEL_EXACT"], "1")
        with self.assertRaisesRegex(ValueError, "one exact selector"):
            exact.legacy("job\tfixed calls\njob/flat\tfixed calls", fixed=True)


class ExactCommandTests(unittest.TestCase):
    def test_both_outputs_must_be_available_before_measurement(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            raw = folder / "raw.jsonl"
            host = folder / "host.json"
            host.write_text("existing")
            cmd = [sys.executable, runner.__file__, folder / "binary", folder / "binary",
                   "--test", "unused", "--case", "unused", "--raw-file", raw, "--host-file"]
            for second in (host, raw):
                result = subprocess.run([*cmd, second], text=True, capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(raw.exists())
                self.assertEqual(host.read_text(), "existing")

    def test_legacy_raw_groups_labels_but_jsonl_keeps_each_observation(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            fixture = folder / "fixture"
            fixture.write_text("#!/usr/bin/env python3\n"
                               "print('test family ... backend neon')\n"
                               "for label in ['job/1', 'job/2']:\n"
                               "    print(label, '100.00 ns/call', '[98, 102]', '64 calls/batch', sep=chr(9))\n")
            fixture.chmod(0o700)
            raw = folder / "raw.jsonl"
            cmd = [sys.executable, runner.__file__, fixture, fixture, "--test", "family", "--pairs", "2",
                   "--case", "job/", "--raw", "--raw-file", raw]
            result = subprocess.run(cmd, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            grouped = [json.loads(line) for line in result.stderr.splitlines() if '"per_call"' in line]
            self.assertEqual(len(grouped), 4)
            self.assertTrue(all(r["per_call"] == {"job/1": 100, "job/2": 100} for r in grouped))
            self.assertTrue(all(r["calls"] is None and r["reported_backends"] == ["neon"] for r in grouped))
            self.assertEqual(len(raw.read_text().splitlines()), 8)

    def test_cpu_derived_units_in_command_output(self):
        rows = observations(lambda *_: 100, pairs=2, repeats=1)
        for row in rows:
            row.update(unit=CPU_UNIT, calls=128, total_N=200_000_000, total_2N=328_000_000,
                       fixed_order=["N", "2N"], value=1_000_000)
        argv = ["compare", "a", "b", "--test", "test", "--before-case", "a", "--after-case", "b",
                "--control", "--pairs", "2", "--cpu-time"]
        output = io.StringIO()
        with patch.object(sys, "argv", argv), patch.object(runner, "run_comparison", return_value=rows), redirect_stdout(output):
            runner.main()
        self.assertIn("CPU ns/pixel ", output.getvalue())
        self.assertIn("CPU ns/block ", output.getvalue())
        self.assertNotIn("Mpx/s", output.getvalue())

    def test_output_must_be_new_even_when_it_links_to_an_input(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            fixture = folder / "binary"
            fixture.write_bytes(b"untouched")
            alias = folder / "alias"
            os.link(fixture, alias)
            for option in ("--host-file", "--raw-file"):
                cmd = [sys.executable, runner.__file__, fixture, fixture, "--test", "unused",
                       "--case", "unused", option, alias]
                result = subprocess.run(cmd, text=True, capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("File exists", result.stderr)
                self.assertEqual(fixture.read_bytes(), b"untouched")

    def test_exact_copy_control_across_resolved_backends(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            fixture = folder / "fixture"
            fixture.write_text("""#!/usr/bin/env python3
import json
import os

case = os.environ["SPLOT_KERNEL"]
policy = os.environ["SPLOT_SIMD"]
mode = "list" if "SPLOT_KERNEL_LIST" in os.environ else "verify" if "SPLOT_KERNEL_VERIFY" in os.environ else "time"
fingerprint = "fnv1a64:0000000000000002" if case == "changed" else "fnv1a64:0000000000000001"
descriptor = json.dumps(dict(version=1, parity=True, operation="reset-output", pixels_per_call=32))
fields = ["SPLOT_KERNEL_RECORD", "splot_decode", case, "reset", descriptor, fingerprint,
          policy, policy, "copy-only", "false", mode]
value = 400 if policy == "sse2" else 320
fields += ["4", json.dumps([value] * 9)] if mode == "time" else [""]
print("test filters::pilot ... " + chr(9).join(fields))
print("ok")
""")
            fixture.chmod(0o700)
            raw = folder / "copy.jsonl"
            cmd = [sys.executable, runner.__file__, fixture, fixture, "--test", "pilot",
                   "--before-case", "copy", "--after-case", "copy", "--before-backend", "sse2",
                   "--after-backend", "avx2", "--pairs", "6", "--repeats", "2", "--control",
                   "--raw-file", raw]
            result = subprocess.run(cmd, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            rows = [json.loads(line) for line in raw.read_text().splitlines()]
            self.assertEqual({row["contract"]["resolved_backend"] for row in rows}, {"sse2", "avx2"})
            stats = summarize(rows, True, 6, 2)[0]
            self.assertAlmostEqual(stats["change_pct"], -20)
            self.assertEqual(stats["aa_noise_pct"], 0)
            self.assertEqual(stats["verdict"], "control")
            self.assertEqual(stats["after_per_pixel"], 2.5)

            different = folder / "different"
            different.write_text(fixture.read_text() + "\n# Separate binary content.\n")
            different.chmod(0o700)
            raw.unlink()
            cmd[3] = different
            cmd[cmd.index("--pairs") + 1] = "2"
            cmd[cmd.index("--repeats") + 1] = "1"
            result = subprocess.run(cmd, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(all(not json.loads(line)["same_implementation"]
                                for line in raw.read_text().splitlines()))

            raw.unlink()
            cmd[3] = fixture
            cmd[cmd.index("--after-case") + 1] = "changed"
            result = subprocess.run(cmd, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("input_fingerprint", result.stderr)
            self.assertEqual(raw.read_bytes(), b"")

    def test_exact_command_runs_parity_before_timing(self):
        # A libtest stand-in records process order and can inject a parity failure.
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            fixture = folder / "fixture"
            fixture.write_text("""#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

env = os.environ
case = env["SPLOT_KERNEL"]
mode = "list" if "SPLOT_KERNEL_LIST" in env else "verify" if "SPLOT_KERNEL_VERIFY" in env else "time"
with Path(env["TEST_ACTIVITY"]).open("a") as out:
    print(mode, case, file=out)
if mode != "list" and ("--exact" not in sys.argv or sys.argv[1] != "filters::pilot"):
    sys.exit(1)
if mode == "verify" and env.get("TEST_FAIL") == case:
    print("Mismatch in guarded output.")
    sys.exit(1)
descriptor = json.dumps(dict(version=1, parity=True, pixels_per_call=32))
fields = ["SPLOT_KERNEL_RECORD", "splot_decode", case, "job", descriptor, "fnv1a64:0000000000000001",
          "auto", "neon", case, "false", mode]
fields += ["4", json.dumps([400] * 9)] if mode == "time" else [""]
print("test filters::pilot ... " + chr(9).join(fields))
print("ok")
""")
            fixture.chmod(0o700)
            log = folder / "activity"
            raw = folder / "raw.jsonl"
            cmd = [sys.executable, runner.__file__, fixture, fixture, "--test", "pilot",
                   "--before-case", "a", "--after-case", "b", "--pairs", "2", "--raw-file", raw]
            env = dict(os.environ, TEST_ACTIVITY=str(log))
            failed = subprocess.run(cmd, text=True, capture_output=True, env=dict(env, TEST_FAIL="b"))
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("Mismatch in guarded output", failed.stderr)
            self.assertEqual(log.read_text().splitlines(), ["list a", "list b", "verify a", "verify b"])
            raw.unlink()
            completed = subprocess.run(cmd, text=True, capture_output=True, env=env)
            self.assertEqual(completed.returncode, 0, completed.stderr)
            rows = [json.loads(line) for line in raw.read_text().splitlines()]
            self.assertEqual([r["side"] for r in rows], ["before", "after", "after", "before"])
            self.assertEqual(summarize(rows, False, 2, 1)[0]["verdict"], "inconclusive")


if __name__ == "__main__":
    unittest.main()
