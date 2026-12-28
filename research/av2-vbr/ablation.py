# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Pair each experiment with an explicit reference at unchanged settings on development data."""

import argparse
import collections
import itertools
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
    "sign_conflict",
    "densify",
    "midpoints",
    "peak_ratio",
    "packet95_ratio",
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


def compare(anchor, test, base_arm, passes, expected):
    baseline = groups(
        row
        for row in anchor
        if row["passes"] == str(passes) and (row.get("arm") or "stock") == base_arm
    )
    names = sorted({r["arm"] for r in test})
    if not baseline or not names:
        raise ValueError("no curves to compare")
    for trial in names:
        by = groups(row for row in test if row["arm"] == trial and row["passes"] == "2")
        if not by:
            raise ValueError("trial requires two passes")
        for key, b in sorted(by.items()):
            a = baseline.get(key, [])
            row = dict(
                zip(KEYS, key, strict=True),
                base=base_arm,
                base_passes=passes,
                trial=trial,
                n=len(b),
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
                )
                for k in ("median_abs", "p95_abs", "worst_abs"):
                    row[k] = pair["test"][k]
                row["midpoints"] = " ".join(str(x) for x in pair["midpoints"])
                row["one_count"] = sum(int(x["q1_count"]) for x in b)
                for label, k in (("peak_ratio", "peak_bits"), ("packet95_ratio", "p95_bits")):
                    row[label] = max(int(y[k]) / int(x[k]) for x, y in zip(a, b, strict=True))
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
    args = cli.parse_args()
    base, test = map(read_csv, (args.base, args.test))
    if args.receipts:
        join_receipts(base, read_csv(args.receipts))
    rates = list(map(int, args.rates.split(",")))
    rows = list(
        itertools.chain.from_iterable(
            compare(base, test, args.anchor, int(p), rates) for p in args.passes.split(",")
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
                    round(r[k], 3)
                    for k in ("pchip", "cubic", "peak_ratio", "packet95_ratio", "worst_abs")
                ],
            )


if __name__ == "__main__":
    main()
