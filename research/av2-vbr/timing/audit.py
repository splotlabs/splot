# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check each accepted timing result from the individual process receipts."""

import argparse
import datetime
import math
from pathlib import Path

import frozen
import host
from native import campaign, load, suite_digest


def middle(values):
    if len(values) != 4 or any(not math.isfinite(v) or v <= 0 for v in values):
        raise ValueError("invalid batch")
    low, high = sorted(values)[1:3]
    return (low + high) / 2


def check_pair(path, names, scores, result, jobs):
    batch = len(result["attempts"]) - 1
    if batch not in range(3) or result["attempts"][batch]["faults"]:
        raise ValueError("invalid accepted attempt")
    for previous in result["attempts"][:batch]:
        if not previous["faults"]:
            raise ValueError("skipped a clean attempt")
    for side, name in zip("ab", names, strict=True):
        if any(result[side].get(k) != v for k, v in scores[name].items()):
            raise ValueError("summary differs from verified score")
    last_end = None
    for phase in ("aa", "ab"):
        data = {"a": [], "b": []}
        for pair, order in enumerate((("a", "b"), ("a", "b"), ("b", "a"), ("a", "b"), ("b", "a"))):
            for side in order:
                folder = path / f"{batch}-{phase}-{pair}-{side}"
                receipt = load(folder / "trial.json")
                start = datetime.datetime.fromisoformat(receipt["started"])
                end = datetime.datetime.fromisoformat(receipt["ended"])
                if end < start or (last_end and start < last_end):
                    raise ValueError("concurrent or reordered trials")
                last_end = end
                if (phase, pair, side) == ("aa", 0, "a"):
                    initial = receipt["before"]
                if any(host.drift(initial, receipt[k]) for k in ("before", "after")):
                    raise ValueError("environmental drift in accepted trial")
                expected = names[int(phase == "ab" and side == "b")]
                score = scores[expected]
                if receipt["point"] != expected or any(
                    receipt[k] != score[k] for k in ("exe_sha256", "ivf_sha256")
                ):
                    raise ValueError("trial identity mismatch")
                job = dict(jobs[expected], audit=False)
                commands = campaign.commands(score["executable"], job, score["source"], score)
                processes = [load(folder / f"encode{i + 1}.json") for i in range(len(commands))]
                if any(j["exit"] != 0 for j in processes) or processes != receipt["processes"]:
                    raise ValueError("missing or failed process")
                for process, cmd in zip(processes, commands, strict=True):
                    argv = process["argv"]
                    if job.get("cpus"):
                        if Path(argv[0]).name != "taskset":
                            raise ValueError("missing CPU placement")
                        cmd = [argv[0], "-c", ",".join(map(str, job["cpus"]))] + cmd
                    if (
                        argv != cmd
                        or process["cpu_s"] != process["user_s"] + process["sys_s"]
                        or min(process[k] for k in ("wall_s", "cpu_s", "peak_kib")) <= 0
                    ):
                        raise ValueError("invalid timed process or settings")
                costs = {
                    "wall_s": sum(j["wall_s"] for j in processes),
                    "cpu_s": sum(j["user_s"] + j["sys_s"] for j in processes),
                    "peak_kib": max(j["peak_kib"] for j in processes),
                }
                if any(receipt[k] != v for k, v in costs.items()):
                    raise ValueError("per-process totals disagree")
                if pair:
                    data[side].append(dict(costs, jobs=processes))
        matched = True
        if phase == "ab":
            for side in "ab":
                groups = zip(*(row["jobs"] for row in data[side]), strict=True)
                expected = [
                    {k: middle([p[k] for p in group]) for k in ("wall_s", "cpu_s", "peak_kib")}
                    for group in groups
                ]
                if result[side]["process_medians"] != expected:
                    raise ValueError("per-process medians disagree")
        for key in ("wall_s", "cpu_s", "peak_kib"):
            a, b = [[row[key] for row in data[s]] for s in "ab"]
            ratios = [y / x for x, y in zip(a, b, strict=True)]
            ratio = middle(b) / middle(a)
            if phase == "aa":
                if key != "peak_kib" and (
                    abs(ratio - 1) > 0.03 + 1e-12
                    or middle([1 + abs(v - 1) for v in ratios]) > 1.03 + 1e-12
                ):
                    raise ValueError("accepted noisy A/A")
                continue
            if (middle(a), middle(b)) != (result["a"][key], result["b"][key]):
                raise ValueError("median mismatch")
            if key != "peak_kib":
                matched &= max(abs(ratio - 1), abs(middle(ratios) - 1)) <= 0.05 + 1e-12
        if phase == "ab" and matched != result["matched_time"]:
            raise ValueError("matched-time decision disagrees")


def audit(path):
    request = load(path / "request.json")
    plan = request["plan"]
    jobs = request["campaign"]["points"]
    if plan["suite_sha256"] != suite_digest(plan, jobs):
        raise ValueError("workload lock mismatch")
    threads = host.placement(request["hardware"], plan["host"], plan["budget"], plan["cpus"])
    if plan["mode"] == "frozen":
        if request["harness_sha256"] != frozen.sources():
            raise ValueError("audit requires the archived harness revision")
        oracle = request["campaign"]["tools"]["avmdec"]
        if plan["builds"][oracle]["revision"] != frozen.ORACLE:
            raise ValueError("decoder source differs from the frozen oracle")
        frozen.audit_grid(plan, jobs)
    scores = load(path / "verified.json")
    if set(scores) != set(jobs) or any(
        job["threads"] != threads
        or job["cpus"] != plan["cpus"]
        or scores[name]["source_sha"] != plan["builds"][job["binary"]]["revision"]
        or scores[name]["exe_sha256"] != plan["builds"][job["binary"]]["binary_sha256"]
        for name, job in jobs.items()
    ):
        raise ValueError("archived score, placement or build mismatch")
    results = load(path / "summary.json")["pairs"]
    for i, (names, result) in enumerate(zip(plan["pairs"], results, strict=True)):
        if (
            result["names"] != names
            or "blocked" in result
            or load(path / str(i) / "pair.json") != result
        ):
            raise ValueError(f"incomplete or inconsistent pair {i}")
        check_pair(path / str(i), names, scores, result, jobs)
    if not results:
        raise ValueError("empty campaign")
    return len(results)


def compare_runs(runs, native_set):
    seen, signatures, differences = set(), {}, []
    suites = {plan["suite_sha256"] for plan, _ in runs}
    if len(suites) != 1:
        raise ValueError("inconsistent native workloads")
    for plan, rows in runs:
        host, budget = plan["host"], plan["budget"]
        if (host, budget) in seen or (native_set and plan["mode"] != "frozen"):
            raise ValueError("duplicate placement or unfrozen workload")
        seen.add((host, budget))
        for point, row in rows.items():
            references = signatures.setdefault(point, {})
            for other, ref in references.items():
                if any(row[k] != ref[k] for k in ("input_sha256", "fps", "frames", "keys")):
                    raise ValueError(f"{point} input or displayed keys changed")
                if host == other and row["exe_sha256"] != ref["exe_sha256"]:
                    raise ValueError(f"{point} binary changed across CPU budgets")
                changed = [k for k in ("ivf_sha256", "raw_sha256") if row[k] != ref[k]]
                if changed:
                    if host == other and row["engine"] == "splot":
                        raise ValueError(f"{point} Splot output changed across CPU budgets")
                    differences.append((point, other, host, budget, changed))
            references.setdefault(host, row)
    if native_set and seen != {
        ("apple", "1T"),
        ("apple", "4T"),
        ("intel", "1T"),
        ("intel", "4T"),
        ("intel", "all"),
    }:
        raise ValueError("incomplete native hosts or CPU budgets")
    return differences


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("directory", type=Path, nargs="+")
    cli.add_argument("--native-set", action="store_true")
    args = cli.parse_args()
    runs = []
    for path in args.directory:
        print(path, audit(path), "paired comparisons verified")
        runs.append((load(path / "request.json")["plan"], load(path / "verified.json")))
    for difference in compare_runs(runs, args.native_set):
        print("Review output variation", *difference)
