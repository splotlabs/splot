# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Pair each experiment with an explicit reference at unchanged settings on development data."""

import argparse
import collections
import itertools
import math
from bisect import bisect_left
from pathlib import Path

from measure import check_pairs, read_csv
from report import rd_pair
from tables import save

KEYS = ["source", "content", "preset", "threads", "keyint"]
MATCH = [
    "title_id",
    "input_sha256",
    "frames",
    "fps",
    "depth",
    "width",
    "height",
    "keys",
    "scorer_sha256",
]
METRICS = ("xpsnr_y", "xpsnr_611", "psnr_y")
SUMMARY = [
    *KEYS,
    "base",
    "base_passes",
    "trial",
    "n",
    "metric",
    "pchip",
    "cubic",
    "lo",
    "hi",
    "coverage",
    "crossing",
    "cubic_crossing",
    "cubic_turnback",
    "sign_conflict",
    "densify",
    "midpoints",
    "roster_checked",
    "same_target_peak_ratio",
    "same_target_packet95_ratio",
    "common_peak_ratio",
    "common_packet95_ratio",
    "common_knots",
    "exact_knots",
    "burst_invalid",
    "common_worst_s_y",
    "common_worst_at_kbps",
    "common_last_s_y",
    "common_last_at_kbps",
    "common_p95_jump_y",
    "common_jump_at_kbps",
    "temporal_invalid",
    "one_count",
    "median_abs",
    "p95_abs",
    "worst_abs",
    "invalid",
]


def groups(rows):
    by = collections.defaultdict(list)
    for r in rows:
        if r["split"] != "dev" or r["engine"] != "splot":
            raise ValueError("Splot development only")
        by[tuple(r[k] for k in KEYS)].append(r)
    return by


def bursts(a, b):
    """Bound packet ratios and temporal changes at the knots of both log-rate curves."""
    data = {}
    names = (("peak_ratio", "peak_bits"), ("packet95_ratio", "p95_bits"))
    has_bits = all(r.get("payload_bits") for r in a + b)

    def rates(rows):
        x = [int(r["payload_bits"]) if has_bits else float(r["actual_kbps"]) for r in rows]
        if any(not math.isfinite(j) or j <= 0 for j in x) or any(
            j <= i for i, j in itertools.pairwise(x)
        ):
            raise ValueError("invalid or nonmonotone payload")
        return x

    for label, k in names:
        if any(int(r[k]) <= 0 for r in a + b):
            raise ValueError("nonpositive burst size")
        data["same_target_" + label] = max(int(y[k]) / int(x[k]) for x, y in zip(a, b, strict=True))
    try:
        x, y = rates(a), rates(b)
    except ValueError as err:
        return {**data, "burst_invalid": str(err), "temporal_invalid": str(err)}
    lo, hi = max(x[0], y[0]), min(x[-1], y[-1])
    if hi <= lo:
        reason = "insufficient delivered rate interval"
        return {**data, "burst_invalid": reason, "temporal_invalid": reason}
    knots = sorted(z for z in set(x + y) if lo <= z <= hi)
    data.update(common_knots=len(knots), exact_knots=len(set(x) & set(y)))

    def value(rows, grid, at, k):
        j = bisect_left(grid, at)
        if grid[j] == at:
            return float(rows[j][k])
        weight = math.log(at / grid[j - 1]) / math.log(grid[j] / grid[j - 1])
        return float(rows[j - 1][k]) * (1 - weight) + float(rows[j][k]) * weight

    for label, k in names:
        data["common_" + label] = max(value(b, y, z, k) / value(a, x, z, k) for z in knots)
    if any(r.get("temporal_exclusion") for r in a + b):
        return {**data, "temporal_invalid": "excluded display-frame quality"}
    columns = (("worst", "worst_s_y", min), ("last", "last_s_y", min), ("jump", "p95_jump_y", max))
    kbps = {z: float(r["actual_kbps"]) for z, r in zip(x + y, a + b, strict=True)}
    diagnostics = {}
    for label, k, extreme in columns:
        if any(r.get(k) in (None, "") or not math.isfinite(float(r[k])) for r in a + b):
            return {**data, "temporal_invalid": "missing or nonfinite " + k}
        change, point = extreme((value(b, y, z, k) - value(a, x, z, k), z) for z in knots)
        diagnostics["common_" + k] = change
        diagnostics["common_" + label + "_at_kbps"] = kbps[point]
    data.update(diagnostics)
    return data


def compare(anchor, test, base_arm, passes, expected, roster=None, original=None):
    baseline = groups(
        row
        for row in anchor
        if row["passes"] == str(passes) and (row.get("arm") or "stock") == base_arm
    )
    required = collections.defaultdict(set)
    if roster is not None:
        for r in roster:
            item = tuple(r[k] for k in KEYS)
            if item in required[r["arm"]]:
                raise ValueError("repeated registered group")
            required[r["arm"]].add(item)
        if not required or not {r["arm"] for r in test}.issubset(required):
            raise ValueError("unregistered trial or empty roster")
    else:
        for arm in {r["arm"] for r in test}:
            required[arm].update(groups(test))
    names = sorted(required)
    if not baseline or not names:
        raise ValueError("no curves to compare")
    for trial in names:
        by = groups(row for row in test if row["arm"] == trial and row["passes"] == "2")
        if not set(by).issubset(required[trial]):
            raise ValueError("unregistered curve")
        for key in sorted(required[trial]):
            b = by.get(key, [])
            a = baseline.get(key, [])
            row = dict(
                zip(KEYS, key, strict=True),
                base=base_arm,
                base_passes=passes,
                trial=trial,
                n=len(b),
                roster_checked=roster is not None,
            )
            try:
                if {int(x["target_kbps"]) for x in b} != set(expected):
                    raise ValueError("incomplete or unexpected trial ladder")
                a, b = check_pairs(a, b, fields=MATCH)
                if any(not x["raw_sha256"] or not x["scorer_sha256"] for x in a + b):
                    raise ValueError("missing decoder or scorer records")
                if any(x.get("saturated", "") not in ("False", "0", "", "None") for x in a + b):
                    raise ValueError("saturated metric")
                pair = rd_pair(
                    [{**x, "saturated": False} for x in a],
                    [{**x, "saturated": False} for x in b],
                    metrics=METRICS,
                    original=original,
                )
                for k in ("median_abs", "p95_abs", "worst_abs"):
                    row[k] = pair["test"][k]
                row["midpoints"] = " ".join(str(x) for x in pair["midpoints"])
                row["one_count"] = sum(int(x["q1_count"]) for x in b)
                row.update(bursts(a, b))
                for metric, result in pair["metrics"].items():
                    yield {**row, "metric": metric, **result}
            except (ValueError, TypeError, ZeroDivisionError) as err:
                for metric in METRICS:
                    yield {**row, "metric": metric, "invalid": str(err)}


def join_receipts(rows, receipts):
    verification = {}
    for r in receipts:
        key = (r["id"], r["ivf_sha256"], r["frames"])
        if key in verification or not r["raw_sha256"]:
            raise ValueError(f"duplicate or missing decoder record {key[0]}")
        verification[key] = r["raw_sha256"]
    for r in rows:
        digest = verification.get((r["id"], r["ivf_sha256"], r["frames"]))
        if not digest or r.get("raw_sha256") and r["raw_sha256"] != digest:
            raise ValueError(f"unverified {r['id']}")
        r["raw_sha256"] = digest


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    cli.add_argument("base", type=Path)
    cli.add_argument("test", type=Path)
    cli.add_argument("--anchor", default="stock")
    cli.add_argument("--receipts", type=Path)
    cli.add_argument("--passes", default="2")
    cli.add_argument("--rates", default="250,500,1000,2000")
    cli.add_argument("--original", help="original four targets before adding intermediate points")
    cli.add_argument(
        "--roster", type=Path, help="preregistered CSV with arm and all five grouping fields"
    )
    args = cli.parse_args()
    base, test = map(read_csv, (args.base, args.test))
    if args.receipts:
        join_receipts(base, read_csv(args.receipts))
    rates = list(map(int, args.rates.split(",")))
    rows = list(
        itertools.chain.from_iterable(
            compare(
                base,
                test,
                args.anchor,
                int(p),
                rates,
                read_csv(args.roster) if args.roster else None,
                list(map(int, args.original.split(","))) if args.original else None,
            )
            for p in args.passes.split(",")
        )
    )
    save(args.out, rows, SUMMARY)
    for r in rows:
        if r["metric"] == "xpsnr_y":
            print(
                *(r[k] for k in ("source", "content", "preset", "keyint", "base_passes", "trial")),
                r["invalid"]
                if "invalid" in r
                else [
                    round(r[k], 3) if k in r else None
                    for k in (
                        "pchip",
                        "cubic",
                        "common_peak_ratio",
                        "common_packet95_ratio",
                        "worst_abs",
                    )
                ],
            )


if __name__ == "__main__":
    main()
