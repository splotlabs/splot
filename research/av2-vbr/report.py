# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Reduce scored points while retaining invalid titles, outliers, and interpolation sensitivity."""

import collections
import itertools
import math
from statistics import fmean, median

from measure import bd, check_pairs, percent_order

METRICS = ("xpsnr_y", "xpsnr_611", "psnr_y", "ms_ssim", "ssimulacra2", "cvvdp")


def errors(points):
    values = [float(p["error_pct"]) for p in points]
    if not values or not all(map(math.isfinite, values)):
        raise ValueError("no error distribution")
    absolute = list(map(abs, values))
    return {
        "n": len(values),
        "bias": fmean(values),
        "mean_abs": fmean(absolute),
        "median_abs": median(absolute),
        "p95_abs": percent_order(absolute, 0.95),
        "worst_abs": max(absolute),
        "overshoot_gt5": sum(x > 5 for x in values),
        "undershoot_gt5": sum(x < -5 for x in values),
        "outliers": [
            [p.get("id", p.get("title_id")), p["target_kbps"], x]
            for p, x in zip(points, values, strict=True)
            if abs(x) > 5
        ],
    }


def within_cost(anchor, test, tol=0.05):
    for field in ("wall_s", "cpu_s"):
        a, b = (float(row[field]) for row in (anchor, test))
        if not (a > 0 and b > 0 and math.isfinite(a + b) and abs(b / a - 1) <= tol + 1e-12):
            return False
    return True


def extra_points(rates):
    return [
        round(math.sqrt(i * j))
        for i, j in itertools.pairwise(sorted(rates))
        if i < round(math.sqrt(i * j)) < j
    ]


def missing_points(rates, dense, original=None):
    seen = sorted(rates)
    if original is None:
        if len(seen) not in (4, 7):
            raise ValueError("partial ladder needs its registered four targets")
        original = seen if len(seen) == 4 else seen[::2]
    original = sorted(original)
    if len(set(original)) != 4 or len(original) != 4 or original[0] <= 0:
        raise ValueError("invalid registered ladder")
    mids = set(extra_points(original))
    if not set(original).issubset(seen) or not set(seen).issubset(set(original) | mids):
        raise ValueError("incomplete ladder or unregistered midpoint")
    return sorted(mids.difference(seen)) if dense or seen != original else []


def rd_pair(a, b, metrics=METRICS, match_work=False, original=None):
    a, b = check_pairs(a, b)
    if any(p.get("saturated") for p in a + b):
        raise ValueError("saturated quality")
    results = {}
    for metric in metrics:
        try:
            if any(row.get(metric) is None for row in a + b):
                raise ValueError("unavailable metric")
            results[metric] = bd(a, b, metric)
        except (ValueError, TypeError, OverflowError) as err:
            results[metric] = {"invalid": str(err)}
    costs = [
        i["target_kbps"] for i, j in zip(a, b, strict=True) if match_work and not within_cost(i, j)
    ]
    dense = any(v.get("densify") for v in results.values())
    return {
        "metrics": results,
        "anchor": errors(a),
        "test": errors(b),
        "unmatched_cost": costs,
        "midpoints": missing_points([int(p["target_kbps"]) for p in a], dense, original),
    }


def estimate(classes, seed=1):
    """For each replicate sample whole titles within class, then give classes equal weight."""
    import numpy as np

    if not classes or any(not v for v in classes.values()):
        raise ValueError("missing class")
    rng = np.random.default_rng(seed)
    simulated = np.zeros(10000)
    means = {}
    for name in sorted(classes):
        values = np.asarray(classes[name], dtype="f8")
        if not np.all(np.isfinite(values)):
            raise ValueError("nonfinite observations")
        means[name] = float(values.mean())
        simulated += rng.choice(values, size=(10000, len(values))).mean(axis=1) / len(classes)
    lo, hi = np.quantile(simulated, [0.025, 0.975])
    return {
        "by_class": means,
        "mean": fmean(means.values()),
        "ci95": [float(lo), float(hi)],
        "worst_class": max(means.values()),
        "worst_title": max(max(v) for v in classes.values()),
    }


def pooled(rows, metric, expected_classes, *, roster):
    """Rows are one original title each under a single locked configuration pair."""
    records = list(rows)
    if not records or len({r["title_id"] for r in records}) != len(records):
        raise ValueError("empty sample or repeated original title")
    blockers = []
    actual = {r["title_id"]: r["class"] for r in records}
    if actual != roster:
        blockers.append(["all", "original title roster or class mismatch"])
    pchip, cubic = collections.defaultdict(list), collections.defaultdict(list)
    bad = []
    for row in records:
        title = row["title_id"]
        series = row.get("metrics", {}).get(metric, {})
        if "pchip" not in series:
            bad.append(title)
            continue
        if row.get("unmatched_cost"):
            blockers.append([title, "unmatched cost"])
        if row.get("midpoints"):
            blockers.append([title, "needs intermediate rates"])
        if series["sign_conflict"]:
            blockers.append([title, "interpolation reverses sign"])
        if series.get("cubic_turnback"):
            blockers.append([title, "nonmonotone cubic on the common interval"])
        pchip[row["class"]].append(series["pchip"])
        cubic[row["class"]].append(series["cubic"])
    if len(bad) > 0.2 * len(records):
        blockers.append(["all", "over 20% invalid titles"])
    if set(pchip) != set(expected_classes):
        blockers.append(["all", "incomplete classes"])
    if not pchip:
        return {"invalid": bad, "blockers": blockers}
    p, c = estimate(pchip), estimate(cubic)
    if any(d["ci95"][0] <= 0 <= d["ci95"][1] for d in (p, c)):
        blockers.append(["all", "paired interval includes zero"])
    if p["mean"] * c["mean"] < 0:
        blockers.append(["all", "aggregate sign conflict"])
    return {"invalid": bad, "blockers": blockers, "pchip": p, "cubic": c}


def quality_gate(summary):
    reasons = []
    for name, target, per_class, worst in (
        ("xpsnr_y", -1, 1, 2),
        ("xpsnr_611", 0, None, 3),
        ("ssimulacra2", 0, None, 5),
        ("cvvdp", 0, None, 5),
    ):
        scores = summary.get(name)
        if not scores or scores.get("blockers"):
            reasons.append(f"{name} incomplete or inconclusive")
            continue
        for method in ("pchip", "cubic"):
            values = scores[method]
            if values["mean"] > target or values["worst_title"] > worst:
                reasons.append(f"{name} {method} exceeds aggregate or title guard")
            if per_class is not None and (
                values["worst_class"] > per_class or values["ci95"][1] >= 0
            ):
                reasons.append(f"{name} {method} class or interval guard")
    return reasons
