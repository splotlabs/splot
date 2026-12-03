# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Compare two release test binaries with identical isolated kernel fixtures."""

import argparse
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys


def run(binary, test, selector, counter, calls, cpu_time=False, backend=None, observed=None):
    env = {**os.environ, "SPLOT_KERNEL": selector}
    if backend:
        env["SPLOT_SIMD"] = backend
    env.pop("SPLOT_KERNEL_CALLS", None)
    env.pop("SPLOT_KERNEL_LIST", None)
    env.pop("SPLOT_KERNEL_SMOKE", None)
    env.pop("SPLOT_KERNEL_SCREEN", None)
    env.setdefault("RUST_MIN_STACK", "16777216")
    command = [binary, test, "--ignored", "--nocapture", "--test-threads=1"]
    if counter or cpu_time:
        env["SPLOT_KERNEL_CALLS"] = str(calls)
    if counter:
        command = [*counter, "--", *command]
    if cpu_time:
        import resource

        def children_cpu_ns():
            usage = resource.getrusage(resource.RUSAGE_CHILDREN)
            return round((usage.ru_utime + usage.ru_stime) * 1e9)

        started = children_cpu_ns()
    result = subprocess.run(
        command, env=env,
        check=True, stdout=subprocess.PIPE, text=True,
    )
    if backend or observed is not None:
        # One libtest filter can select many tests. Only announcements from the
        # test that emitted a measurement can establish its selected backend.
        for test_output in re.split(r"^test [^\n]+? \.\.\. ", result.stdout, flags=re.MULTILINE):
            if not re.search(r"\t(?:fixed calls|[0-9.]+ ns/call)", test_output):
                continue
            active = set(re.findall(r"^backend (\w+)$", test_output, re.MULTILINE))
            if observed is not None:
                observed.update(active)
            if backend and (len(active) != 1 or (backend != "auto" and active != {backend})):
                raise SystemExit(f"Case did not confirm runtime backend {backend!r} (reported {active!r})")
    if counter or cpu_time:
        elapsed = children_cpu_ns() - started if cpu_time else 0
        labels = re.findall(r"(\S+)\tfixed calls", result.stdout)
        if labels != [selector]:
            raise SystemExit(f"Fixed-work measurement requires one exact case. Matched {labels!r}")
        if cpu_time:
            return {selector: elapsed}
        total = re.search(r"Instrumentation results: ([0-9,]+) instructions executed", result.stdout)
        if not total:
            raise SystemExit("Missing DynamoRIO instruction count")
        return {selector: int(total[1].replace(",", ""))}
    cases = {}
    for match in re.finditer(r"(\S+)\t([0-9.]+) ns/call\t", result.stdout):
        name, ns = match.groups()
        if name in cases or float(ns) <= 0:
            raise SystemExit(f"Duplicate case or invalid timing from {binary}: {name} {ns}")
        cases[name] = float(ns)
    if not cases:
        raise SystemExit(f"No measurements from {binary} for {test!r} / {selector!r}")
    return cases


def cpu_snapshot():
    """Linux jiffies, excluding guest time already included in user/nice."""
    path = Path("/proc/stat")
    if not path.exists():
        return {}
    rows = (line.split() for line in path.read_text().splitlines() if line.startswith("cpu"))
    return {row[0]: [int(v) for v in row[1:9]] for row in rows}


def report_activity(start):
    end = cpu_snapshot()
    if "cpu" not in start or "cpu" not in end:
        return
    names = ["cpu"]
    if hasattr(os, "sched_getaffinity"):
        affinity = sorted(os.sched_getaffinity(0))
        print(f"CPU affinity {affinity}", file=sys.stderr)
        if len(affinity) == 1:
            cpu = affinity[0]
            names.append(f"cpu{cpu}")
            siblings = Path(f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list")
            if siblings.exists():
                for group in siblings.read_text().strip().split(","):
                    bounds = [int(value) for value in group.split("-")]
                    names.extend(f"cpu{i}" for i in range(bounds[0], bounds[-1]+1) if i != cpu)
    for name in names:
        if name in start and name in end:
            delta = [b-a for a, b in zip(start[name], end[name])]
            total = sum(delta)
            if total:
                busy = 100 * (1 - (delta[3] + delta[4]) / total)
                print(f"{name} busy during comparison {busy:.1f}%", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--test", required=True, help="libtest name or substring")
    parser.add_argument("--case", required=True, help="substring of the printed case label")
    parser.add_argument("--pairs", type=int, default=4)
    for side in ("before", "after"):
        parser.add_argument(f"--{side}-backend", choices=("auto", "sse2", "avx2", "avx512", "neon"),
                            help=f"select the {side} backend for runtime-dispatched fixtures")
    parser.add_argument("--raw", action="store_true", help="emit per-run JSON measurements and execution order to stderr")
    parser.add_argument("--control", action="store_true",
                        help="include a second baseline in each round and report the A/A range")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--cpu-time", action="store_true",
                      help="measure native child process CPU time per fixed call (Unix)")
    mode.add_argument("--instructions", type=Path, metavar="CLIENT",
                        help="count instructions with the built Splot DynamoRIO client")
    parser.add_argument("--calls", type=int, default=2048,
                        help="fixed calls in first counter run (second uses twice as many)")
    args = parser.parse_args()
    counter = []
    unit = "ns/call"
    if args.instructions or args.cpu_time:
        if not (1 <= args.calls <= (2**32-1)//2):
            parser.error("--calls must permit both N and 2N positive u32 calls")
    if args.cpu_time:
        unit = "CPU ns/call"
    if args.instructions:
        home = os.environ.get("DYNAMORIO_HOME")
        if not home:
            parser.error("--instructions requires DYNAMORIO_HOME")
        counter = [Path(home) / "bin64/drrun", "-c", args.instructions.resolve()]
        unit = "instructions/call"
    if args.pairs < 2:
        parser.error("--pairs must be at least 2")
    binaries = [args.before.resolve(), args.after.resolve()]
    backends = [args.before_backend, args.after_backend]
    if args.control:
        binaries.append(binaries[0])
        backends.append(backends[0])
    activity = cpu_snapshot()
    paired = {}
    for pair in range(args.pairs):
        times = [{} for _ in binaries]
        # Rotate all positions and reverse each cycle to balance drift across rounds.
        if args.control:
            orders = ((0, 1, 2), (1, 2, 0), (2, 0, 1), (2, 1, 0), (0, 2, 1), (1, 0, 2))
        else:
            orders = ((0, 1), (1, 0))
        for position, side in enumerate(orders[pair % len(orders)], 1):
            observed = set() if args.raw else None
            second = None
            first = run(binaries[side], args.test, args.case, counter, args.calls, args.cpu_time, backends[side], observed)
            if counter or args.cpu_time:
                second = run(binaries[side], args.test, args.case, counter, args.calls * 2, args.cpu_time, backends[side], observed)
                delta = (second[args.case] - first[args.case]) / args.calls
                if args.cpu_time and second[args.case] - first[args.case] < 100_000_000:
                    raise SystemExit("CPU time delta below 100 ms. Increase --calls and repeat.")
                if delta <= 0:
                    raise SystemExit("Nonpositive instruction delta. Increase --calls and check fixture.")
                times[side] = {args.case: delta}
            else:
                times[side] = first
            if args.raw:
                print(json.dumps(dict(round=pair + 1, position=position, side=("before", "after", "control")[side],
                                      binary=str(binaries[side]), requested_backend=backends[side],
                                      reported_backends=sorted(observed), unit=unit,
                                      per_call=times[side], calls=args.calls if second is not None else None,
                                      total_N=first if second is not None else None, total_2N=second)), file=sys.stderr)
        if any(t.keys() != times[0].keys() for t in times[1:]) or (pair and times[0].keys() != paired.keys()):
            raise SystemExit("Case names differ between runs. Check fixtures and backend selection.")
        for name in times[0]:
            paired.setdefault(name, []).append(tuple(t[name] for t in times))
    report_activity(activity)
    header = f"case\tbefore {unit}\tafter {unit}\tpaired change\tpaired range"
    print(header + ("\tA/A range" if args.control else ""))
    for name, rows in sorted(paired.items()):
        before, after, *control = zip(*rows)
        change = [100 * (b / a - 1) for a, b in zip(before, after)]
        output = (f"{name}\t{statistics.median(before):.2f}\t{statistics.median(after):.2f}"
                  f"\t{statistics.median(change):+.1f}%\t[{min(change):+.1f}%, {max(change):+.1f}%]")
        if control:
            noise = [100 * (b / a - 1) for a, b in zip(before, control[0])]
            output += f"\t[{min(noise):+.1f}%, {max(noise):+.1f}%]"
        print(output)


if __name__ == "__main__":
    main()
