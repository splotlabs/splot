# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check the live fit oracle against committed display and coding identities."""

import argparse
import json
from pathlib import Path

from measure import digest
from tables import save
from traces import load

FIELDS = ["index", "display", "count", "max", "budget", "base", "best", "feasible", "selected", "best_bits", "low", "jumps", "ties", "peak", "misses", "skipped"]


def parse(line, depth):
    pairs = [part.split("=", 1) for part in line.split()[1:]]
    if [pair[0] for pair in pairs] != FIELDS:
        raise ValueError("missing, reordered or duplicate field")
    row = {k: int(v) for k, v in pairs}
    if min(row.values()) < 0 or depth not in (8, 10):
        raise ValueError("invalid domain")
    q, exact, limit = row["base"], row["best"], row["max"]
    if not (1 <= exact <= q <= limit <= 65535 and limit >= 255 + (depth - 8) * 24):
        raise ValueError("invalid search bounds")
    if row["count"] == 0 or row["jumps"] + row["ties"] >= limit:
        raise ValueError("invalid count")
    if bool(row["jumps"]) != bool(row["peak"]):
        raise ValueError("rise conflicts with peak")
    if not row["jumps"] and (row["misses"] or q != exact):
        raise ValueError("miss on a monotone curve")
    if bool(row["skipped"]) != bool(row["misses"]) or row["skipped"] >= limit:
        raise ValueError("invalid prefix-minimum replay")
    if row["feasible"] != int(row["low"] <= row["budget"]):
        raise ValueError("infeasible price or invalid marker")
    if min(row["selected"], row["best_bits"]) < row["low"]:
        raise ValueError("live minimum inconsistent")
    if (q == exact and row["selected"] != row["best_bits"]) or (
        not row["feasible"] and exact != limit
    ):
        raise ValueError("incorrect fallback")
    if row["feasible"] and row["best_bits"] > row["budget"]:
        raise ValueError("invalid linear oracle")
    return row


def inspect(root):
    meta = json.loads((root / "scored.json").read_text())
    if (
        root.name != meta["id"]
        or meta.get("experiment", {}).get("SPLOT_RND_DOMAIN") != "1"
        or meta["ivf_sha256"] != digest(root / "out.ivf")
        or meta["frames"] > 32768
    ):
        raise ValueError("unmatched or oversized experiment")
    _, final = load(root)
    rows = []
    for line in (root / "encode1.stderr").read_text().splitlines():
        if line.startswith("domain "):
            row = parse(line, meta["depth"])
            location = row["display"]
            if location >= len(final) or final[location]["order"] != row["index"]:
                raise ValueError("unmatched display / coding identity")
            rows.append(row)
    summary = {
        k: meta[k]
        for k in (
            "id",
            "frames",
            "depth",
            "exe_sha256",
            "input_sha256",
            "ivf_sha256",
            "raw_sha256",
        )
    }
    summary.update(
        fits=len(rows),
        estimates=sum(r["max"] for r in rows),
        ties=sum(r["ties"] for r in rows),
        increasing=sum(bool(r["jumps"]) for r in rows),
        jumps=sum(r["jumps"] for r in rows),
        largest_increase=max((r["peak"] for r in rows), default=0),
        fragile=sum(bool(r["misses"]) for r in rows),
        peak_skip=max((r["skipped"] for r in rows), default=0),
        infeasible=sum(1 - r["feasible"] for r in rows),
        different=sum(r["base"] != r["best"] for r in rows),
        max_gap=max((r["base"] - r["best"] for r in rows), default=0),
        invalid=sum(r["feasible"] and r["selected"] > r["budget"] for r in rows),
    )
    return summary, rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    summary, cases = [], []
    for path in sorted(args.input.glob("*/scored.json")):
        item, rows = inspect(path.parent)
        summary.append(item)
        cases.extend(dict(id=item["id"], fit=i, **r) for i, r in enumerate(rows))
    if not cases:
        raise ValueError("no live fits")
    for tag, data in [("summary", summary), ("fits", cases)]:
        save(args.out.with_suffix(f".{tag}.csv"), data, list(data[0]))
    print(
        len(summary),
        len(cases),
        sum(r["increasing"] for r in summary),
        sum(r["different"] for r in summary),
    )


if __name__ == "__main__":
    main()
