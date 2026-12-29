# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Export public, labelled experimental results without local paths or shared-machine timing claims."""

import argparse
import itertools
import json
import math
import statistics
from pathlib import Path

from group_prices import grants
from measure import digest, read_csv
from reconcile import reconcile, terminal
from tables import POINTS, save
from traces import load

EXTRA = [
    "arm",
    "binary",
    "exe_sha256",
    "settings",
    "trace",
    "peak_kib",
    "frame_score_sha256",
    "avmdec_sha256",
    "overdraw",
    "temporal_exclusion",
    "saturated",
    *[f"budget{n}" for n in (9, 22, 24, 48, 72, 96)],
]
ROLES = [
    "arm",
    "id",
    "frames",
    "probe_key",
    "key",
    "order_diff",
    "group_diff",
    "role_diff",
    "ref_diff",
    "anchor_diff",
    "layer_diff",
    "tlayer_diff",
    "refresh_diff",
    "row_diff",
    "probe_screen",
    "screen",
    "probe_bits",
    "probe_display",
    "committed_bits",
    "display_bits",
    "retries",
    "max_retries",
    "first_q",
    "last_q",
    "p95_dq",
    "predicted_bits",
    "median_abs_residual",
    "archived_order",
    "archived_q",
    "archived_bits",
    "archived_l1",
    "fresh_order",
    "fresh_q",
    "fresh_bits",
    "fresh_l1",
]
BANDS = [
    "arm",
    "id",
    "start",
    "end",
    "probe_pct",
    "final_pct",
    "payload_pct",
    "grant",
    "forecast",
    "coded",
    "display",
    "mean_q",
    "frame_y",
]
EVENTS = [
    "arm",
    "id",
    "start",
    "count",
    "committed",
    "active",
    "granted",
    "remaining",
    "floor_deficit",
]


def read(path):
    return json.loads(path.read_text())


def bands(root, meta, first, last):
    q = read_csv(root / "scores.stdout")
    if len(q) != len(first) + 1 or [int(row["index"]) for row in q[:-1]] != list(range(len(first))):
        raise ValueError("unmatched frame quality")

    def total(rows, field):
        return sum(row[field] for row in rows)

    def pct(rows, n, m, display=False):
        def bits(part):
            return total(part, "bits") + (total(part, "display_bits") if display else 0)

        return 100 * bits(rows[n:m]) / bits(rows) if bits(rows) else None

    def summary(i, j):
        part = last[i:j]
        qp = [r["q"] for r in part if r["kind"] != "Display"]
        scores = [float(row["xpsnr_y"]) for row in q[i:j]]
        return {
            "arm": meta["arm"],
            "id": meta["id"],
            "start": i,
            "end": j,
            "probe_pct": pct(first, i, j),
            "final_pct": pct(last, i, j),
            "payload_pct": pct(last, i, j, True),
            "grant": total(part, "grant"),
            "forecast": total(part, "predicted"),
            "coded": total(part, "bits"),
            "display": total(part, "display_bits"),
            "mean_q": statistics.fmean(qp) if qp else None,
            "frame_y": statistics.fmean(scores) if all(map(math.isfinite, scores)) else None,
        }

    groups = [
        summary(k, k + len(list(part)))
        for k, part in itertools.groupby(last, key=lambda r: r["group"])
    ]
    sections = (
        [
            summary(i, j)
            for i, j in [(0, 30), (30, 60), (60, 90), (90, 120), (120, 130)]
            if j <= len(first)
        ]
        if len(first) == 130
        else [summary(i, min(i + 24, len(last))) for i in range(0, len(last), 24)]
    )
    return groups, sections


def role(root, meta, first, last):
    from measure import percent_order

    info = read(root / "trace.json")
    for field in ("layer", "tlayer"):
        info[field + "_diff"] = sum(a[field] != b[field] for a, b in zip(first, last, strict=True))
    for label, flag in (("refresh", 32), ("row", 8)):
        info[label + "_diff"] = sum(
            bool((a["flags"] ^ b["flags"]) & flag) for a, b in zip(first, last, strict=True)
        )
    for label, rows in (("probe_screen", first), ("screen", last)):
        info[label] = sum(bool(r["flags"] & 8) for r in rows)
    info["max_retries"] = max(max(0, r["attempts"] - 1) for r in last)
    q = [r["q"] for r in last if r["kind"] != "Display"]
    info["last_q"] = q[-1]
    info["p95_dq"] = percent_order([abs(a - b) for a, b in itertools.pairwise(q)] or [0], 0.95)
    if "proxy0" in info and "proxy1" in info:
        for i, k in enumerate(("archived", "fresh")):
            values = info["proxy" + str(i)]
            for label, field in (
                ("order", "order_diff"),
                ("q", "qp_diff"),
                ("bits", "bits_diff"),
                ("l1", "bits_l1"),
            ):
                info[k + "_" + label] = values[field]
    return {"arm": meta["arm"], "id": meta["id"], **info}


def export(dest, arms):
    points, roles, windows, segments, admissions = [], [], [], [], []
    seen = set()
    for arm, folder in arms:
        folder = Path(folder)
        files = sorted(folder.glob("*/scored.json"))
        if not files:
            raise ValueError(f"{folder} has no results")
        for path in files:
            meta = read(path)
            root = path.parent
            meta.setdefault("id", root.name)
            if (
                (arm, meta["id"]) in seen
                or root.name != meta["id"]
                or digest(root / "out.ivf") != meta["ivf_sha256"]
            ):
                raise ValueError("stale or duplicate experiment")
            seen.add((arm, meta["id"]))
            extra = root / "perception.json"
            if extra.exists():
                metrics = read(extra)
                if any(
                    meta.get(k) != metrics[k]
                    for k in ("input_sha256", "ivf_sha256", "raw_sha256", "frames", "fps", "depth")
                ):
                    raise ValueError("unmatched perceptual data")
                meta.update(metrics)
            meta.update(
                arm=arm,
                source=Path(meta["source"]).stem,
                binary=Path(meta["binary"]).name,
                settings=json.dumps(
                    [meta.get("experiment", {}), meta.get("extra", [])],
                    sort_keys=True,
                    separators=(",", ":"),
                ),
            )
            for k, v in meta.get("budget_pct", {}).items():
                meta["budget" + k] = v
            if meta.get("trace"):
                first, last = load(root)
                roles.append(role(root, meta, first, last))
                w, s = bands(root, meta, first, last)
                windows.extend(w)
                segments.extend(s)
                meta["stats_bits"] = sum(r["bits"] for r in last)
                meta["missing_bits"] = meta["payload_bits"] - meta["stats_bits"]
                if "SPLOT_RND_GROUP" in meta["experiment"]:
                    grants(first, last, meta, (root / "encode1.stderr").read_text())
                elif meta["experiment"].get("SPLOT_RND_ALLOC") in ("book", "floor"):
                    settle = reconcile(root)
                    meta["overdraw"] = -settle["residual"]
                    admissions.extend(
                        {"arm": arm, "id": meta["id"], **item} for item in settle["admissions"]
                    )
                elif "SPLOT_RND_END_KEY" in meta["experiment"]:
                    terminal(first, meta["experiment"], (root / "encode1.stderr").read_text())
            points.append(meta)
    for name, rows, cols in (
        ("points", points, [*POINTS, *EXTRA]),
        ("roles", roles, ROLES),
        ("windows", windows, BANDS),
        ("segments", segments, BANDS),
        ("admissions", admissions, EVENTS),
    ):
        if rows:
            save(dest.with_suffix("." + name + ".csv"), rows, cols)
            print(name, len(rows))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("prefix", type=Path)
    cli.add_argument("arms", nargs="+", help="label=directory")
    args = cli.parse_args()
    export(args.prefix, [p.split("=", 1) for p in args.arms])
