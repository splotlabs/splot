# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Reduce measured pairs without inventing a speed or quality operating point."""

import itertools
import math
import re
from statistics import median


def positive(value):
    return type(value) in (float, int) and math.isfinite(value) and value > 0


def schedule():
    # One warm-up on each side, then four balanced pairs.
    for index, order in enumerate((("a", "b"), ("a", "b"), ("b", "a"), ("a", "b"), ("b", "a"))):
        for side in order:
            yield index, side


def medians(rows):
    if [(r["pair"], r["side"]) for r in rows] != list(schedule()):
        raise ValueError("unbalanced, incomplete or reordered trials")
    metrics = ("wall_s", "cpu_s", "peak_kib")
    if any(not positive(row.get(k)) for row in rows for k in metrics):
        raise ValueError("invalid trial cost")
    sides = {s: [r for r in rows if r["pair"] and r["side"] == s] for s in "ab"}
    summary = {s: {k: median(r[k] for r in group) for k in metrics} for s, group in sides.items()}
    for side, group in sides.items():
        if "processes" in group[0]:
            processes = zip(*(r["processes"] for r in group), strict=True)
            summary[side]["process_medians"] = [
                {k: median(p[k] for p in jobs) for k in metrics} for jobs in processes
            ]
    ratios = {
        k: [b[k] / a[k] for a, b in zip(sides["a"], sides["b"], strict=True)] for k in metrics
    }
    summary["ratios"] = ratios
    summary["median_ratio"] = {k: median(v) for k, v in ratios.items()}
    summary["aa_noise"] = max(
        max(abs(summary["b"][k] / summary["a"][k] - 1), median(abs(v - 1) for v in ratios[k]))
        for k in ("wall_s", "cpu_s")
    )
    return summary


def diagnostic(row, sample):
    if sample is None:
        return {}, ["missing latency receipt"]
    for field in (
        "input_sha256",
        "exe_sha256",
        "ivf_sha256",
        "frames",
        "packets",
        "threads",
        "passes",
    ):
        if sample.get(field) != row[field]:
            raise ValueError(f"{field} in latency receipt differs from scored stream")
    gaps = sample.get("measurement_gaps", [])
    if not isinstance(gaps, list) or not all(isinstance(item, str) and item for item in gaps):
        raise ValueError("invalid diagnostic gaps")
    gaps = list(gaps)
    times = (
        "first_packet_s",
        "p99_packet_interval_s",
        "drain_s",
        "pass1_wall_s",
        "pass1_cpu_s",
        "pass2_wall_s",
        "pass2_cpu_s",
    )
    for field in times:
        value = sample.get(field)
        if value is None:
            gaps.append(f"missing {field}")
        elif field.startswith("pass1_") and row["passes"] == 1:
            if value != 0:
                raise ValueError("one pass must not charge a separate pass 1")
        elif not positive(value):
            raise ValueError(f"invalid {field}")
    if sample.get("runtime_simd") in (None, "", "unknown"):
        gaps.append("unverified SIMD")
    if "instrumented_exe_sha256" in sample and not re.fullmatch(
        "[a-f0-9]{64}", sample["instrumented_exe_sha256"]
    ):
        raise ValueError("invalid instrumented executable digest")
    if sample.get("latency_source") == "external-process":
        gaps.append("process boundaries only")
    elif sample.get("latency_source") not in ("encoder-events", "externally observed writes"):
        gaps.append("unknown latency source")
    return sample, gaps


def compare(rows, costs):
    a, b = [rows[side] for side in "ab"]
    result = {"a": a, "b": b, "paired_ratios": costs["ratios"], "gaps": [], "guards": []}
    result["matched_time"] = all(
        abs(ratio - 1) <= 0.05 + 1e-12
        for k in ("wall_s", "cpu_s")
        for ratio in (b[k] / a[k], costs["median_ratio"][k])
    )
    result["within_quality"] = b["actual_kbps"] <= a["actual_kbps"] and all(
        b[k] >= a[k] for k in ("xpsnr_y", "xpsnr_611", "worst_s_y")
    )
    result["ratios"] = {k: b[k] / a[k] for k in ("wall_s", "cpu_s", "peak_kib", "actual_kbps")}
    result["delta_db"] = {
        k: b[k] - a[k] for k in ("xpsnr_y", "xpsnr_611", "worst_s_y", "last_s_y", "p95_jump_y")
    }
    flags = [k for k in ("worst_s_y", "last_s_y") if result["delta_db"][k] < -0.5]
    if result["delta_db"]["p95_jump_y"] > 0.5:
        flags.append("p95_jump_y")
    for k in ("p95_bits", "peak_bits"):
        result["ratios"][k] = b[k] / a[k]
        if result["ratios"][k] > 1.20:
            flags.append(k)
    result["at_observed_rates"] = {
        "requires_rate_match": a["actual_kbps"] != b["actual_kbps"],
        "temporal_or_burst_flags": flags,
    }
    if a["actual_kbps"] == b["actual_kbps"]:
        result["guards"].extend(flags)
    if result["ratios"]["peak_kib"] > 1.02:
        result["guards"].append("peak_kib")
    for side in "ab":
        result["gaps"].extend(f"{side}: {name}" for name in rows[side]["diagnostic_gaps"])
        row = rows[side]
        if row["engine"] != "splot" and row["passes"] != len(row.get("process_medians", [])):
            result["gaps"].append(f"{side}: no external pass boundary")
    if a["diagnostic"].get("latency_source") != b["diagnostic"].get("latency_source"):
        result["gaps"].append("different latency definitions")
    else:
        for k in ("first_packet_s", "p99_packet_interval_s", "drain_s"):
            if all(row["diagnostic"].get(k) is not None for row in (a, b)):
                result["ratios"][k] = b["diagnostic"][k] / a["diagnostic"][k]
                if result["ratios"][k] > 1.10:
                    result["guards"].append(k)
    return result


def dominates(a, b):
    # Lower costs and rate error are better, higher quality is better.
    def key(row):
        return (
            row["wall_s"],
            row["cpu_s"],
            row["actual_kbps"],
            row["abs_error_pct"],
            -row["xpsnr_y"],
            -row["xpsnr_611"],
            -row["worst_s_y"],
        )

    left, right = key(a), key(b)
    return all(x <= y for x, y in zip(left, right, strict=True)) and (
        left != right or a["point"] < b["point"]
    )


def reduce_pairs(pairs):
    """Report each configured curve separately. No averaging away unmatched targets."""
    curves, groups = {}, {}
    for pair in pairs:
        if "a" not in pair:
            continue
        a, b = pair["a"], pair["b"]
        key = (a["title_id"], a["input_sha256"], a["setting"], b["setting"])
        curves.setdefault(key, []).append(pair)
        # Multiple A/B comparisons may time the same anchor. Keep samples paired.
        group = (a["title_id"], a["target_kbps"], a["point"])
        groups.setdefault(group, []).append(pair)
    fronts = []
    for key, group in sorted(groups.items()):
        valid = [pair for pair in group if pair["matched_time"]]
        candidates = [p["b"] for p in valid]
        fronts.append(
            {
                "title_id": key[0],
                "suite": group[0]["a"].get("suite", group[0]["a"]["split"]),
                "class": group[0]["a"]["class"],
                "target_kbps": key[1],
                "anchor": key[2],
                "matched_time": sorted(
                    r["point"] for r in candidates if not any(dominates(t, r) for t in candidates)
                ),
                "quality_at_least_anchor": sorted(
                    p["b"]["point"] for p in group if p["within_quality"]
                ),
                "unmatched": sorted(p["b"]["point"] for p in group if not p["matched_time"]),
            }
        )
    curve_results = []
    for (title, sha, first, second), group in sorted(curves.items()):
        group.sort(key=lambda p: p["a"]["target_kbps"])
        rates = [p["a"]["target_kbps"] for p in group]
        gaps = []
        if len(set(rates)) != len(rates) or len(rates) < 4:
            gaps.append("need four distinct target rates")
        unmatched = [p["a"]["target_kbps"] for p in group if not p["matched_time"]]
        if unmatched:
            gaps.append("unmatched wall or CPU at one or more targets")
        for k in ("actual_kbps", "xpsnr_y", "xpsnr_611"):
            x, y = [[p[side][k] for p in group] for side in "ab"]
            if any(any(a >= b for a, b in itertools.pairwise(row)) for row in (x, y)):
                gaps.append(f"duplicate or nonmonotone {k}")
            span = max(x[-1], y[-1]) - min(x[0], y[0])
            common = min(x[-1], y[-1]) - max(x[0], y[0])
            if common <= 0 or (k != "actual_kbps" and common < span / 2):
                gaps.append(f"insufficient common {k}")
        curve_results.append(
            {
                "title_id": title,
                "suite": group[0]["a"].get("suite", group[0]["a"]["split"]),
                "class": group[0]["a"]["class"],
                "input_sha256": sha,
                "a": first,
                "b": second,
                "rates": rates,
                "unmatched_cost": unmatched,
                "blockers": gaps,
            }
        )
    return {
        "fronts": fronts,
        "curves": curve_results,
        "no_comparator": not any(row["matched_time"] for row in fronts),
        "no_external_match": not any(
            pair.get("matched_time") and pair["b"]["engine"] != pair["a"]["engine"]
            for pair in pairs
        ),
        "no_matched_curve": not any(not row["blockers"] for row in curve_results),
    }
