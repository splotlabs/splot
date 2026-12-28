# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Audit development *-common.pairs.csv, *-common.curves.csv and the BlueSky midpoint replay.

Run python3 -B independent/check_bd.py /path/to/av2-vbr [--details] from a results checkout.
Inputs are CSVs only. No codec invocation or writes. The figures verify arithmetic on archived
observations. They cannot certify media provenance, metering, coverage of a sealed roster or speed.
"""

import argparse
import csv
import json
import math
import statistics
from collections import Counter, defaultdict
from fractions import Fraction
from itertools import pairwise
from pathlib import Path

from sensitivity import bd_rate, packet_ratios

METRICS = ("xpsnr_y", "xpsnr_611", "psnr_y")
IDENTITY = (
    "title_id",
    "input_sha256",
    "width",
    "height",
    "depth",
    "frames",
    "fps",
    "keys",
    "scorer_sha256",
)
# Explicit table provenance. The two quantizer comparisons have different controls.
FILES = {
    "plan8": ("camera", "plan8"),
    "q": ("q-all", "q-all"),
    "q-controls": ("stress", "q-all"),
}


def read(path):
    with path.open(newline="") as stream:
        rows = list(csv.DictReader(stream))
    if not rows or any(None in r or None in r.values() for r in rows):
        raise ValueError(f"{path.name} empty or malformed")
    return rows


def setting(r):
    return (
        r.get("source") or r["title"],
        r["content"],
        r["preset"],
        r.get("threads", "1"),
        r["keyint"],
    )


def group(p):
    return (*setting(p), p.get("arm") or "stock", p["passes"])


def error(row):
    rate = Fraction(int(row["payload_bits"]), 1000 * int(row["frames"])) * Fraction(row["fps"])
    target = int(row["target_kbps"])
    if (
        rate <= 0
        or target <= 0
        or not math.isclose(float(rate), float(row["actual_kbps"]), rel_tol=1e-12)
    ):
        raise ValueError(f"{row['id']} inconsistent delivered rate")
    pct = float(100 * (rate / target - 1))
    if not math.isclose(pct, float(row["error_pct"]), abs_tol=1e-10):
        raise ValueError(f"{row['id']} inconsistent rate error")
    return abs(pct)


def index(rows):
    by = defaultdict(dict)
    for r in rows:
        key, rate = group(r), int(r["target_kbps"])
        if r["split"] != "dev" or r["engine"] != "splot" or rate in by[key]:
            raise ValueError(f"{key} unexpected point or duplicate target {rate}")
        if r.get("saturated") not in (None, "", "0", "False"):
            raise ValueError(f"{r['id']} saturated point")
        error(r)
        by[key][rate] = r
    return by


def validate_identity(a, b):
    for k in IDENTITY:
        if not a[0][k] or len({p[k] for p in a + b}) != 1:
            raise ValueError(f"changes across a ladder in {k}")
    for arm in (a, b):
        for k in ("exe_sha256", "settings"):
            if len({r.get(k) for r in arm if r.get(k)}) > 1:
                raise ValueError(f"changes within one arm in {k}")


def midpoints(rates):
    if len(rates) not in (4, 7) or len(set(rates)) != len(rates):
        raise ValueError("incomplete or duplicate grid")
    original = rates if len(rates) == 4 else rates[::2]
    mids = [round(math.sqrt(i * j)) for i, j in pairwise(original)]
    if len(rates) == 7 and rates[1::2] != mids:
        raise ValueError("wrong geometric midpoints")
    return mids if len(rates) == 4 else []


def verify_fields(row, expected, maxima):
    for k, v in expected.items():
        if isinstance(v, float):
            found = float(row[k])
            if math.isclose(found, v, abs_tol=1e-8, rel_tol=1e-11):
                maxima[k] = max(maxima[k], abs(found - v))
                continue
        elif row[k] == str(v):
            continue
        raise ValueError(f"{setting(row)} {row['metric']} {k}: CSV {row[k]}, expected {v}")


def audit_group(rows, left, right, maxima):
    first = rows[0]
    if sorted(r["metric"] for r in rows) != sorted(METRICS):
        raise ValueError("missing or duplicate metric")
    if set(left) != set(right):
        why = f"unpaired rates {sorted(left.keys() ^ right.keys())}"
        for row in rows:
            verify_fields(row, {"invalid": why, "pchip": "", "cubic": "", "n": len(right)}, maxima)
        return []
    rates = sorted(left)
    mids = midpoints(rates)
    a, b = ([side[t] for t in rates] for side in (left, right))
    validate_identity(a, b)
    results = [bd_rate(a, b, row["metric"]) for row in rows]
    requested = mids if any(r["densify"] for r in results) else []
    shared = {"invalid": ""}
    if "trial" in first:
        misses = sorted(error(r) for r in b)
        shared.update(
            packet_ratios(a, b),
            n=len(b),
            burst_invalid="",
            midpoints=" ".join(map(str, requested)),
            one_count=sum(int(p["q1_count"]) for p in b),
            median_abs=statistics.median(misses),
            p95_abs=misses[math.ceil(0.95 * len(b)) - 1],
            worst_abs=misses[-1],
        )
    for row, result in zip(rows, results, strict=True):
        expected = {k: v for k, v in result.items() if k != "largest_gap"}
        verify_fields(row, {**shared, **expected}, maxima)
    return [
        dict(
            source=setting(row),
            metric=row["metric"],
            base_passes=row.get("base_passes", "1"),
            trial=row.get("trial", "stock"),
            **result,
        )
        for row, result in zip(rows, results, strict=True)
    ]


def audit_table(path, anchors, trials):
    baseline, tests = map(index, (anchors, trials))
    by = defaultdict(list)
    for row in read(path):
        base = (row.get("base", "stock"), row.get("base_passes", "1"))
        test = (row.get("trial", "stock"), "2")
        by[(base, test, setting(row))].append(row)
    controls = {base for base, _, _ in by}
    registered = {
        "camera-common.curves.csv": {("stock", "1")},
        "stress-common.curves.csv": {("stock", "1")},
        "plan8-common.pairs.csv": {("stock", "1"), ("stock", "2")},
        "q-common.pairs.csv": {("legacy", "2")},
        "q-controls-common.pairs.csv": {("stock", "1"), ("stock", "2")},
        "sky7.pairs.csv": {("stock", "1")},
    }
    expected = {
        (base, key[-2:], key[:-2])
        for base in registered.get(path.name, controls)
        for key in tests
        if key[-1] == "2"
    }
    if set(by) != expected:
        raise ValueError(f"{path.name} incomplete group selection")
    if any(base not in {key[-2:] for key in baseline} for base in controls):
        raise ValueError(f"{path.name} unknown anchor")
    maxima = Counter()
    details = []
    for (base, test, key), rows in by.items():
        a = baseline.get(key + base, {})
        b = tests[key + test]
        details.extend(audit_group(rows, a, b, maxima))
    return {
        "checked": len(details),
        "verified_unpaired": sum(map(len, by.values())) - len(details),
        "max_error": dict(maxima),
        "crossings": sum(r["crossing"] for r in details),
        "cubic_crossings": sum(r["cubic_crossing"] for r in details),
        "cubic_turnbacks": sum(r["cubic_turnback"] for r in details),
        "sign_conflicts": sum(r["sign_conflict"] for r in details),
        "largest_gap": max((r["largest_gap"] for r in details), default=None),
        "largest_method_spread_pp": max(
            (abs(r["cubic"] - r["pchip"]) for r in details), default=None
        ),
        "details": details,
    }


def check_blue(root):
    """Verify every BlueSky anchor and any available midpoint receipts against the seven-point grid."""
    all_rows = read(root / "sky7.points.csv")
    original = [
        p
        for p in read(root / "camera.points.csv")
        if setting(p) == ("BlueSky", "auto", "10", "1", "120")
    ]
    rates = {int(p["target_kbps"]) for p in original}
    if rates != {250, 500, 1000, 2000} or len(original) != 8 or len(all_rows) != 14:
        raise ValueError("incomplete BlueSky 4/7 grids")
    known = {p["id"]: p for p in original}
    mids = root / "sky-mid.points.csv"
    if mids.exists():
        extra = read(mids)
        if len(extra) != 6:
            raise ValueError("incomplete BlueSky midpoint grid")
        known.update({p["id"]: p for p in extra})
    by_id = {p["id"]: p for p in all_rows}
    if len(by_id) != 14 or (mids.exists() and set(known) != set(by_id)):
        raise ValueError("duplicate or missing BlueSky receipt")
    for key, p in known.items():
        q = by_id[key]
        fields = (*IDENTITY, "ivf_sha256", "payload_bits", "target_kbps", "passes")
        if any(p[k] != q[k] for k in fields) or any(float(p[k]) != float(q[k]) for k in METRICS):
            raise ValueError(f"{key} inconsistent BlueSky receipt")
    return all_rows


def check(root, overrides=()):
    inputs = {**FILES, **{label: (a, b) for label, a, b in overrides}}
    tables = {}
    for path in sorted([*root.glob("*-common.pairs.csv"), *root.glob("*-common.curves.csv")]):
        label = path.name.split("-common.", 1)[0]
        a, b = inputs.get(label, (label, label))
        tables[path.name] = audit_table(
            path, read(root / f"{a}.points.csv"), read(root / f"{b}.points.csv")
        )
    if not tables:
        raise ValueError("no common-rate or common-quality tables found")
    if (root / "sky7.pairs.csv").is_file() or (root / "sky7.points.csv").is_file():
        blue = check_blue(root)
        tables["sky7.pairs.csv"] = audit_table(root / "sky7.pairs.csv", blue, blue)
    return tables


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument(
        "--inputs",
        nargs=3,
        metavar=("STEM", "ANCHOR", "TRIAL"),
        action="append",
        default=[],
        help="override point stems, e.g. q-controls stress q-all",
    )
    cli.add_argument(
        "--details", action="store_true", help="include every curve and maximum gap fraction"
    )
    args = cli.parse_args()
    tables = check(args.root, args.inputs)
    if not args.details:
        for report in tables.values():
            report.pop("details")
    print(json.dumps(tables, indent=2, allow_nan=False))
