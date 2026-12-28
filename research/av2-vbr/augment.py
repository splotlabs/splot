# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Join a registered four-point study to independent midpoint encodes without dropping rows."""

import argparse
import math
from collections import defaultdict
from pathlib import Path

from ablation import KEYS, MATCH, join_receipts
from measure import check_pairs, read_csv
from report import extra_points
from tables import save


def expand(initial, more, rates, arm):
    original = sorted(rates)
    middle = extra_points(original)
    if len(original) != 4 or len(set(original)) != 4 or len(set(middle)) != 3:
        raise ValueError("need four distinct targets with three interior points")

    def group(rows, default):
        index = defaultdict(list)
        for r in rows:
            key = tuple(r[k] for k in [*KEYS, "passes"])
            if (r.get("arm") or default) == arm:
                index[key].append({**r, "arm": arm})
        return index

    base = group(initial, "stock")
    target = group(more, arm)
    if not target:
        raise ValueError("no intermediate groups")
    for key, mid in sorted(target.items()):
        selected = base.get(key, [])
        for group_rows, expected in ((selected, original), (mid, middle)):
            if sorted(int(r["target_kbps"]) for r in group_rows) != expected:
                raise ValueError(f"{key} missing rate or duplicate")
        rows = selected + mid
        if any(not r.get("raw_sha256") or not r.get("ivf_sha256") for r in rows):
            raise ValueError("missing decoder receipt")
        for field in ("settings", "exe_sha256", "trace"):
            if len({r.get(field) for r in rows if r.get(field)}) > 1:
                raise ValueError(f"mismatched {field}")
        if arm == "stock" and any(
            r.get("exe_sha256") and r["exe_sha256"] != r["scorer_sha256"] for r in rows
        ):
            raise ValueError("stock bitstream and scorer must use the same binary")
        merged, _ = check_pairs(rows, rows, fields=[*MATCH, "keyint", "split", "engine"])
        for r in merged:
            for name in (
                "error_pct",
                "xpsnr_y",
                "xpsnr_u",
                "xpsnr_v",
                "xpsnr_611",
                "psnr_y",
                "psnr_u",
                "psnr_v",
                "overdraw",
                "worst_s_y",
                "last_s_y",
            ):
                if r.get(name):
                    val = float(r[name])
                    if not math.isfinite(val):
                        raise ValueError(f"nonfinite {name}")
                    if r[name].startswith(("+", "-")):
                        r[name] = val
            yield r


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    cli.add_argument("initial", type=Path)
    cli.add_argument("midpoints", type=Path)
    cli.add_argument("--arm", default="stock")
    cli.add_argument("--rates", default="250,500,1000,2000")
    cli.add_argument("--receipts", type=Path)
    args = cli.parse_args()
    base = read_csv(args.initial)
    if args.receipts:
        join_receipts(base, read_csv(args.receipts))
    more = read_csv(args.midpoints)
    merged = list(expand(base, more, list(map(int, args.rates.split(","))), args.arm))
    save(args.out, merged, list(dict.fromkeys([*base[0], *more[0], "arm"])))
    print(len(merged), "paired base and intermediate points")
