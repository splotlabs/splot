# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Compare release test binaries or two implementations of one kernel workload."""

import argparse
from contextlib import ExitStack
import filecmp
import json
import os
from pathlib import Path
import re
import shlex
import statistics
import subprocess
import sys

from kernel_records import source_name
from kernel_stats import (CPU_UNIT, MAX_CALLS, MIN_CPU_NS, SIDES, SOFTWARE_UNIT,
                          WALL_UNIT, check_calls, comparable, fixed_value, order,
                          same_implementation, summarize)


IDENTITY = ("suite", "test", "selector", "workload_id", "descriptor", "input_fingerprint",
            "requested_policy", "resolved_backend", "implementation", "production_dispatch",
            "implementation_kind", "implementation_isa")


def checked(result):
    if result.returncode:
        raise ValueError(f"Kernel child exited with status {result.returncode}.\n{result.stdout or ''}")
    return result.stdout


class Fixture:
    def __init__(self, binary, test, selector, backend, exact, pin, legacy_exact=False):
        self.binary = binary.resolve()
        self.command = [str(self.binary), test, "--ignored", "--nocapture", "--test-threads=1"]
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("SPLOT_KERNEL")}
        self.env["SPLOT_KERNEL"] = selector
        self.env.setdefault("RUST_MIN_STACK", "16777216")
        if backend:
            self.env["SPLOT_SIMD"] = backend
        self.selector = selector
        self.backend = backend
        self.identity = None
        self.pin = pin
        self.observed_backends = set()
        self.legacy_exact = legacy_exact
        if exact or legacy_exact:
            self.env["SPLOT_KERNEL_EXACT"] = "1"
        if exact:
            self.env["SPLOT_KERNEL_JSON"] = "2"

    def execute(self, command=None, **options):
        env = {**self.env, **options}
        result = subprocess.run(command or self.command, env=env, stdout=subprocess.PIPE,
                                text=True, **self.pin)
        return checked(result)

    def discover(self, suite):
        from kernel_records import exact_record

        found = exact_record(self.execute(SPLOT_KERNEL_LIST="1"), self.selector, suite=suite)
        if found["mode"] != "list":
            raise ValueError("The binary did not return a discovery record.")
        self.identity = {k: found[k] for k in IDENTITY}
        if (not self.identity["workload_id"] or not self.identity["descriptor"]
                or not self.identity["input_fingerprint"]):
            raise ValueError(f"{self.selector} lacks a verified workload. Use --case for legacy timing.")
        if self.backend and (self.identity["requested_policy"] != self.backend or
                             self.backend != "auto" and self.identity["resolved_backend"] != self.backend):
            raise ValueError(f"The fixture did not confirm the requested policy {self.backend}.")
        self.command[1] = self.identity["test"]
        self.command.append("--exact")

    def record(self, stdout, mode):
        from kernel_records import exact_record

        rec = exact_record(stdout, self.selector, suite=self.identity["suite"], test=self.identity["test"])
        if rec["mode"] != mode or any(rec[k] != self.identity[k] for k in IDENTITY):
            raise ValueError(f"The fixture identity or mode changed for {self.selector}.")
        return rec

    def legacy(self, stdout, fixed=False):
        result = {}
        for section in re.split(r"^test [^\n]+? \.\.\. ", stdout, flags=re.MULTILINE):
            timings = re.findall(r"(\S+)\t([0-9.]+) ns/call\t[^\n]*?([0-9]+) calls/batch", section)
            if self.legacy_exact and not fixed:
                timings = [timing for timing in timings if timing[0] == self.selector]
            labels = re.findall(r"(\S+)\tfixed calls", section) if fixed else [r[0] for r in timings]
            if not labels:
                continue
            active = sorted(set(re.findall(r"^backend (\w+)$", section, re.MULTILINE)))
            self.observed_backends.update(active)
            unobserved_auto = self.legacy_exact and self.backend == "auto" and not active
            if self.backend and not unobserved_auto and (len(active) != 1 or self.backend not in ("auto", active[0])):
                raise ValueError(f"The measured test did not confirm backend {self.backend}. It reported {active}.")
            if fixed and labels != [self.selector]:
                raise ValueError(f"Fixed work requires one exact selector. The test reported {labels}.")
            for i, label in enumerate(labels):
                if label in result:
                    raise ValueError(f"The binary reported duplicate selector {label}.")
                result[label] = dict(reported_backends=active)
                if not fixed:
                    result[label].update(value=float(timings[i][1]), calls=int(timings[i][2]))
        if not result:
            raise ValueError(f"No measurements for {self.selector}. Check the libtest filter and selector.")
        return result

    def wall(self):
        stdout = self.execute()
        if self.identity is None:
            return self.legacy(stdout)
        rec = self.record(stdout, "time")
        calls, batches = rec["calls_per_batch"], rec["batch_ns"]
        return {self.identity["workload_id"]: dict(value=statistics.median(batches) / calls,
                                                   calls=calls, batch_ns=batches)}

    def validate_fixed(self, stdout, calls):
        if self.identity is None:
            self.legacy(stdout, fixed=True)
        elif self.record(stdout, "fixed")["calls"] != calls:
            raise ValueError(f"The fixture did not execute {calls} calls.")

    def total(self, calls, counter):
        if counter:
            stdout = self.execute([*counter, "--", *self.command], SPLOT_KERNEL_CALLS=str(calls))
            self.validate_fixed(stdout, calls)
            totals = re.findall(r"Instrumentation results: ([0-9,]+) instructions executed", stdout)
            if len(totals) != 1:
                raise ValueError("The DynamoRIO client did not report one software instruction count.")
            return int(totals[0].replace(",", ""))
        import resource

        def cpu_ns():
            usage = resource.getrusage(resource.RUSAGE_CHILDREN)
            return round((usage.ru_utime + usage.ru_stime) * 1e9)

        started = cpu_ns()
        stdout = self.execute(SPLOT_KERNEL_CALLS=str(calls))
        elapsed = cpu_ns() - started
        self.validate_fixed(stdout, calls)
        return elapsed


def fixed_pair(measure, calls, reverse):
    check_calls(calls)
    counts = [("N", calls), ("2N", 2 * calls)]
    if reverse:
        counts.reverse()
    return {name: measure(n) for name, n in counts}


def calibrate(fixtures, calls):
    """Choose one count for every side. Allow headroom above the CPU time floor."""
    check_calls(calls)
    while True:
        deltas = []
        for i, fixture in enumerate(fixtures):
            totals = fixed_pair(lambda n: fixture.total(n, None), calls, reverse=bool(i))
            deltas.append(totals["2N"] - totals["N"])
        shortest = min(deltas)
        if shortest >= MIN_CPU_NS * 1.25:
            return calls
        if calls == MAX_CALLS:
            raise ValueError("Calibration exceeds the u32 call limit. Select a larger workload.")
        factor = 16 if shortest <= 0 else max(2, min(16, 1.5 * MIN_CPU_NS / shortest))
        calls = min(MAX_CALLS, int(calls * factor))


def setup_host(args, binaries):
    host, collector, setup, pin = {}, None, None, {}
    if sys.platform.startswith("linux"):
        import kernel_linux

        host["linux"] = kernel_linux.preflight(args.core_class, args.cpu)
        pin = kernel_linux.pin_options(host["linux"])
        if args.perf_stat:
            collector = kernel_linux
            setup = kernel_linux.perf_setup(host["linux"])
            host["perf"] = setup
    elif sys.platform == "darwin" and (args.macos_counters or args.host_file):
        import kernel_macos

        host["macos"] = kernel_macos.preflight(dict(zip(SIDES, binaries)))
        if args.macos_counters:
            collector = kernel_macos
    if args.perf_stat and "linux" not in host:
        host["counter_reason"] = "Linux perf requires Linux."
    if args.macos_counters and "macos" not in host:
        host["counter_reason"] = "macOS process counters require macOS."
    if "linux" in host and (args.cpu is not None or args.core_class):
        placement = host["linux"]["placement"]
        if placement["status"] != "selected":
            raise ValueError(f"Cannot use the requested Linux placement. {placement.get('reason', '')}")
        print(f"Linux placement: {placement}", file=sys.stderr)
    if (args.cpu is not None or args.core_class) and "linux" not in host:
        raise ValueError("Core selection requires Linux.")
    return host, pin, collector, setup


def hardware_pair(fixture, calls, reverse, collector, host, setup):
    if collector is None:
        return {"delta": {"status": "unavailable", "reason": host["counter_reason"]}}

    platform = host["macos"] if "macos" in host else host["linux"]

    def measure(n):
        env = {**fixture.env, "SPLOT_KERNEL_CALLS": str(n)}
        result, record = collector.collect(fixture.command, env, platform, setup)
        if result is not None:
            fixture.validate_fixed(checked(result), n)
        return record

    raw = fixed_pair(measure, calls, reverse)
    return dict(raw, calls=calls, order=list(raw), delta=collector.counter_delta(raw["N"], raw["2N"], calls))


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--suite", help="check the suite identity reported by each exact selector")
    parser.add_argument("--test", required=True, help="libtest name or substring")
    parser.add_argument("--after-test", help=argparse.SUPPRESS)
    parser.add_argument("--after-suite", help=argparse.SUPPRESS)
    parser.add_argument("--case", help="legacy mode: select identical labels by substring")
    parser.add_argument("--legacy", action="store_true", help="use --case for older binaries")
    parser.add_argument("--legacy-exact", action="store_true", help=argparse.SUPPRESS)
    for side in ("before", "after"):
        parser.add_argument(f"--{side}-case", help=f"exact {side} selector with fixture verification")
        parser.add_argument(f"--{side}-backend", choices=("auto", "sse2", "avx2", "avx512", "neon"))
    parser.add_argument("--pairs", type=int, default=4, help="paired rounds per repeat")
    parser.add_argument("--repeats", type=int, default=1, help="independent sets of fresh child processes")
    parser.add_argument("--raw", action="store_true", help="print observations to stderr")
    parser.add_argument("--raw-file", type=Path, help="write observations to a new JSONL file")
    parser.add_argument("--host-file", type=Path, help="write platform and activity data to a new JSON file")
    parser.add_argument("--control", action="store_true", help="repeat the baseline in each round")
    parser.add_argument("--best-case", action="store_true", help="show p10 and minimum for at least 10 rounds")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--cpu-time", action="store_true", help="measure native child process CPU time per fixed call")
    mode.add_argument("--instructions", type=Path, metavar="CLIENT", help="count software instructions with DynamoRIO")
    parser.add_argument("--calls", type=int, default=2048, help="starting N for fixed-work calibration")
    parser.add_argument("--cpu", type=int, help="Linux logical CPU")
    parser.add_argument("--core-class", choices=("p", "e"), help="Linux core class")
    hardware = parser.add_mutually_exclusive_group()
    hardware.add_argument("--perf-stat", action="store_true", help="collect Linux hardware counters in separate runs")
    hardware.add_argument("--macos-counters", action="store_true", help="collect macOS process counters in separate runs")
    args = parser.parse_args()
    if args.case is None:
        if not args.before_case or not args.after_case or args.legacy or args.legacy_exact:
            parser.error("Supply both exact selectors, or use --case for legacy timing.")
    elif args.before_case or args.after_case:
        parser.error("Use --case alone or supply both exact selectors.")
    if args.pairs < 2 or args.repeats < 1:
        parser.error("Use at least two pairs and one repeat.")
    if (args.perf_stat or args.macos_counters) and (args.instructions or args.case is not None):
        parser.error("Use exact selectors and native timing for optional hardware counters.")
    return args


def run_comparison(args):
    binaries = [args.before.resolve(), args.after.resolve()]
    outputs = [p.resolve() for p in (args.raw_file, args.host_file) if p]
    if len(set(outputs)) != len(outputs) or any(p in binaries for p in outputs):
        raise ValueError("Use separate paths for raw data, host data and both input binaries.")
    with ExitStack() as files:
        def reserve(path):
            return files.enter_context(path.open("x", encoding="utf-8")) if path else None

        stream = reserve(args.raw_file)
        try:
            host_output = reserve(args.host_file)
        except BaseException:
            if stream:
                try:
                    if os.path.samestat(os.fstat(stream.fileno()), args.raw_file.lstat()):
                        args.raw_file.unlink()
                except FileNotFoundError:
                    pass
            raise
        metadata = {}
        try:
            return measure_comparison(args, binaries, stream, metadata)
        finally:
            if host_output:
                print(json.dumps(metadata, indent=2), file=host_output)


def measure_comparison(args, binaries, stream, metadata):
    backends = [args.before_backend, args.after_backend]
    host, pin, collector, setup = setup_host(args, binaries)
    metadata.update(host)
    exact = args.case is None
    selectors = [args.before_case, args.after_case] if exact else [args.case] * 2
    tests = [args.test, args.after_test or args.test]
    suites = [args.suite, args.after_suite or args.suite]
    fixtures = [Fixture(path, test, selector, backend, exact, pin, legacy_exact=args.legacy_exact)
                for path, test, selector, backend in zip(binaries, tests, selectors, backends)]
    if exact:
        for fixture, suite in zip(fixtures, suites):
            fixture.discover(suite)
        a, b = [f.identity for f in fixtures]
        comparable(a, b)
        for fixture in fixtures:
            fixture.record(fixture.execute(SPLOT_KERNEL_VERIFY="1"), "verify")
    else:
        print("Legacy timing uses printed labels. Fixture identity is unverified.", file=sys.stderr)
    same = exact and filecmp.cmp(*binaries, shallow=False) and same_implementation(a, b)
    counter = []
    unit = CPU_UNIT if args.cpu_time else WALL_UNIT
    if args.instructions:
        home = os.environ.get("DYNAMORIO_HOME")
        if not home:
            raise ValueError("--instructions requires DYNAMORIO_HOME.")
        counter = [str(Path(home) / "bin64/drrun"), "-c", str(args.instructions.resolve())]
        unit = SOFTWARE_UNIT
    want_hw = args.perf_stat or args.macos_counters
    calls = args.calls
    if unit != WALL_UNIT or want_hw:
        calls = calibrate(fixtures, calls)
    if "linux" in host:
        import kernel_linux

        start = kernel_linux.activity_start(host["linux"])
    if args.control:
        fixtures.append(fixtures[0])
    observations = []
    for repeat in range(args.repeats):
        for pair in range(args.pairs):
            for position, side in enumerate(order(pair, args.control), 1):
                fixture = fixtures[side]
                fixture.observed_backends.clear()
                reverse = (repeat + pair + (side == 1)) % 2 == 1
                if unit == WALL_UNIT:
                    samples = fixture.wall()
                else:
                    totals = fixed_pair(lambda n: fixture.total(n, counter), calls, reverse)
                    value = fixed_value(totals["N"], totals["2N"], calls, unit)
                    name = fixture.identity["workload_id"] if exact else fixture.selector
                    samples = {name: dict(value=value, total_N=totals["N"], total_2N=totals["2N"],
                                          calls=calls, fixed_order=list(totals))}
                run = dict(repeat=repeat + 1, round=pair + 1, position=position, side=SIDES[side], unit=unit)
                for name, sample in samples.items():
                    row = dict(schema_version=1, case=name, selector=fixture.selector if exact else name,
                               contract=fixture.identity, same_implementation=same, **run, **sample)
                    if not exact:
                        row["reported_backends"] = sorted(fixture.observed_backends)
                    if want_hw:
                        row["hardware"] = hardware_pair(fixture, calls, reverse, collector, host, setup)
                    observations.append(row)
                    if stream:
                        print(json.dumps(row, allow_nan=False), file=stream, flush=True)
                if args.raw:
                    raw = dict(row if exact else run, binary=str(fixture.binary), requested_backend=fixture.backend,
                               per_call={name: sample["value"] for name, sample in samples.items()},
                               total_N=None, total_2N=None)
                    if not exact:
                        raw.update(reported_backends=sorted(fixture.observed_backends), calls=None)
                    if unit != WALL_UNIT:
                        raw.update(calls=calls, total_N={name: sample["total_N"] for name, sample in samples.items()},
                                   total_2N={name: sample["total_2N"] for name, sample in samples.items()})
                    print(json.dumps(raw, allow_nan=False), file=sys.stderr)
    if "linux" in host:
        metadata["activity"] = kernel_linux.activity_end(host["linux"], start)
        print(json.dumps(metadata["activity"]), file=sys.stderr)
    if "macos" in host:
        import kernel_macos

        metadata["activity"] = kernel_macos.context_snapshot()
    return observations


def main():
    args = parse_args()
    try:
        observations = run_comparison(args)
        results = summarize(observations, args.control, args.pairs, args.repeats)
    except (ValueError, KeyError, TypeError, OSError, ZeroDivisionError, subprocess.SubprocessError) as err:
        raise SystemExit(f"Kernel comparison failed: {err}") from None
    if args.case is not None:
        unit = results[0]["unit"]
        print(f"case\tbefore {unit}\tafter {unit}\tpaired change\tpaired range" + ("\tA/A range" if args.control else ""))
        for result in results:
            def interval(bounds):
                return f"[{bounds[0]:+.1f}%, {bounds[1]:+.1f}%]"
            output = (f"{result['case']}\t{result['before']:.2f}\t{result['after']:.2f}\t"
                      f"{result['change_pct']:+.1f}%\t{interval(result['range_pct'])}")
            print(output + ("\t" + interval(result["aa_range_pct"]) if args.control else ""))
        return
    for side in ("before", "after"):
        identity = next(row["contract"] for row in observations if row["side"] == side)
        print(f"{side}: {identity['selector']}  policy {identity['requested_policy']}"
              f"  backend {identity['resolved_backend']}  implementation {identity['implementation']}"
              f"  source {source_name(identity)}  production dispatch {identity['production_dispatch']}")
    for result in results:
        print(f"{result['case']}  {result['verdict']}  ({result['rounds']} complete rounds)")
        print(f"before {result['before']:.2f} {result['unit']}  after {result['after']:.2f} {result['unit']}"
              f"  paired median {result['change_pct']:+.2f}%  range {result['range_pct']}")
        if result['aa_noise_pct'] is not None:
            print(f"A/A absolute p90 {result['aa_noise_pct']:.2f}%  range {result['aa_range_pct']}")
        for work in ("block", "pixel", "sample", "coefficient"):
            if f"before_per_{work}" in result:
                label = result["unit"].replace("call", work)
                print(f"{label}  before {result[f'before_per_{work}']:.3g}  after {result[f'after_per_{work}']:.3g}")
        if "before_mpx_s" in result:
            print(f"Mpx/s  before {result['before_mpx_s']:.3g}  after {result['after_mpx_s']:.3g}")
        if args.best_case and "before_p10" in result:
            print(f"p10  before {result['before_p10']:.2f}  after {result['after_p10']:.2f}"
                  f"  minimum  before {result['before_min']:.2f}  after {result['after_min']:.2f}")
        print(result['reason'])
        if result["verdict"] == "inconclusive":
            replay = []
            arguments = iter(sys.argv)
            for arg in arguments:
                if arg in ("--raw-file", "--host-file"):
                    next(arguments)
                elif not arg.startswith(("--raw-file=", "--host-file=")):
                    replay.append(arg)
            print("Rerun: " + shlex.join([sys.executable, *replay, "--control", "--pairs", "6", "--repeats", "2"]))
        if "hardware" in result:
            print("Hardware counters: " + json.dumps(result["hardware"]))



if __name__ == "__main__":
    main()
