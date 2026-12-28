# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check each accepted timing result from the individual process receipts."""

import argparse
import math
from pathlib import Path

from native import load, suite_digest


def middle(values):
    if len(values) != 4 or any(not math.isfinite(v) or v <= 0 for v in values):
        raise ValueError("invalid batch")
    low, high = sorted(values)[1:3]
    return (low + high) / 2


def check_pair(path, names, scores, result):
    batch = len(result["attempts"]) - 1
    if batch not in range(3) or result["attempts"][batch]["faults"]:
        raise ValueError("invalid accepted attempt")
    for previous in result["attempts"][:batch]:
        if not previous["faults"]:
            raise ValueError("skipped a clean attempt")
    for side, name in zip("ab", names, strict=True):
        if any(result[side].get(k) != v for k, v in scores[name].items()):
            raise ValueError("summary differs from verified score")
    for phase in ("aa", "ab"):
        data = {"a": [], "b": []}
        for pair in range(1, 5):
            for side in "ab":
                folder = path / f"{batch}-{phase}-{pair}-{side}"
                receipt = load(folder / "trial.json")
                expected = names[int(phase == "ab" and side == "b")]
                score = scores[expected]
                if receipt["point"] != expected or any(
                    receipt[k] != score[k] for k in ("exe_sha256", "ivf_sha256")
                ):
                    raise ValueError("trial identity mismatch")
                count = 2 if score["engine"] == "avm" and score["passes"] == 2 else 1
                jobs = [load(folder / f"encode{i + 1}.json") for i in range(count)]
                if any(j["exit"] != 0 for j in jobs) or jobs != receipt["processes"]:
                    raise ValueError("missing or failed process")
                costs = {
                    "wall_s": sum(j["wall_s"] for j in jobs),
                    "cpu_s": sum(j["user_s"] + j["sys_s"] for j in jobs),
                    "peak_kib": max(j["peak_kib"] for j in jobs),
                }
                if any(receipt[k] != v for k, v in costs.items()):
                    raise ValueError("per-process totals disagree")
                data[side].append(costs)
        matched = True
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
    if plan["suite_sha256"] != suite_digest(plan, request["campaign"]["points"]):
        raise ValueError("workload lock mismatch")
    scores = load(path / "verified.json")
    results = load(path / "summary.json")["pairs"]
    for i, (names, result) in enumerate(zip(plan["pairs"], results, strict=True)):
        if (
            result["names"] != names
            or "blocked" in result
            or load(path / str(i) / "pair.json") != result
        ):
            raise ValueError(f"incomplete or inconsistent pair {i}")
        check_pair(path / str(i), names, scores, result)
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
