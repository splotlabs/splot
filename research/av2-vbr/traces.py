# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Validate a frame decision join, including display-only charges, and compare CLI proxies."""

import argparse
import collections
import itertools
import json
import re
from fractions import Fraction
from pathlib import Path
from statistics import median

from campaign import write_json
from measure import ivf, read_csv


def numbers(row):
    return {k: (v if k == "kind" else int(v) if v else None) for k, v in row.items()}


def load(root):
    root = Path(root)
    meta = json.loads((root / "encoded.json").read_text())
    payload, _ = ivf(root / "out.ivf", meta["frames"], Fraction(meta["fps"]))
    log = (root / "encode1.stderr").read_text()
    rejections = collections.Counter()
    rejected_bits = collections.Counter()
    brackets = {}
    lower_retries = {}
    trial = (meta.get("experiment") or {}).get("SPLOT_RND_FILL")
    fraction = {"half": 8, "tight": 15}.get(trial, 0)
    for match in re.finditer(
        r"rejected pass=(\d+) display=(\d+) attempt=(\d+) q=(\d+) bits=(\d+) room=(\d+)", log
    ):
        pass_id, index, attempt, q, bits, room = map(int, match.groups())
        key = pass_id, index
        if attempt != rejections[key] or not bits:
            raise ValueError(f"{root} invalid rejection {key}")
        if bits > room:
            brackets[key, room] = min(q, brackets.get((key, room), q))
        else:
            if (
                pass_id != 2
                or not 1 <= meta["frames"] <= 8
                or bits >= room * fraction // 16
                or brackets.get((key, room), q) >= q
                or lower_retries.get(key, room) != room
            ):
                raise ValueError(f"{root} invalid rejection {key}")
            lower_retries[key] = room
        rejections[key] += 1
        rejected_bits[key] += bits
    rows = list(map(numbers, read_csv(root / "trace.csv")))
    if len(rows) != 2 * len(payload):
        raise ValueError("trace length mismatch")
    first, last = rows[: len(payload)], rows[len(payload) :]
    for n, data in enumerate((first, last), 1):
        times = collections.Counter()
        for i, row in enumerate(data):
            if (row["pass"], row["display"]) != (n, i) or row["group"] > i:
                raise ValueError(f"{root} bad order")
            if row["kind"] == "Display":
                if row["bits"] or not row["display_bits"] or row["attempts"]:
                    raise ValueError(f"{root} bad display")
            elif row["kind"] not in ("Inter", "Key") or row["bits"] <= 0 or row["packet"] is None:
                raise ValueError(f"{root} incomplete observation")
            else:
                key = n, i
                if key in lower_retries and (
                    row["kind"] != "Key" or row.get("room") != lower_retries.pop(key)
                ):
                    raise ValueError(f"{root} invalid short key retry")
                if row["attempts"] != 1 + rejections.pop(key, 0) or row[
                    "rejected_bits"
                ] != rejected_bits.pop(key, 0):
                    raise ValueError(f"{root} incomplete attempts")
                times[row["packet"]] += row["bits"]
            times[i] += row["display_bits"]
        if n == 2 and [times[i] for i in range(len(data))] != payload:
            raise ValueError(f"{root} trace payload differs from the IVF record lengths")
        match = re.search(
            rf"analysis-record pass={n} count=(\d+) size=(\d+) capacity=(\d+) growths=(\d+) billed=(\d+)",
            log,
        )
        if not match or int(match[1]) != len(payload) or int(match[5]) != sum(times.values()):
            raise ValueError(f"{root} missing reconciliation")
    if rejections or rejected_bits or lower_retries:
        raise ValueError("unmatched rejected attempts")
    return first, last


def summarize(root, *proxies):
    first, last = load(root)
    basic = {
        "frames": len(first),
        "probe_key": [r["display"] for r in first if r["kind"] == "Key"],
        "key": [r["display"] for r in last if r["kind"] == "Key"],
        "order_diff": sum(a["order"] != b["order"] for a, b in zip(first, last, strict=True)),
        "group_diff": sum(a["group"] != b["group"] for a, b in zip(first, last, strict=True)),
        "role_diff": sum(r["role_diff"] for r in last),
        "ref_diff": sum(r["ref_diff"] for r in last),
        "anchor_diff": sum(r["anchor_diff"] for r in last),
        "probe_bits": sum(r["bits"] for r in first),
        "probe_display": sum(r["display_bits"] for r in first),
        "committed_bits": sum(r["bits"] for r in last),
        "display_bits": sum(r["display_bits"] for r in last),
        "retries": sum(max(0, r["attempts"] - 1) for r in last),
        "first_q": last[0]["q"],
        "predicted_bits": sum(r["predicted"] for r in last),
        "median_abs_residual": median(abs(r["residual"]) for r in last),
    }
    groups = []
    for group, part in itertools.groupby(last, key=lambda x: x["group"]):
        part = list(part)
        groups.append(
            {
                "start": group,
                "n": len(part),
                "grant": sum(r["grant"] for r in part),
                "forecast": sum(r["predicted"] for r in part),
                "coded": sum(r["bits"] for r in part),
                "display": sum(r["display_bits"] for r in part),
                "median_q": median(r["q"] for r in part if r["kind"] != "Display")
                if any(r["kind"] != "Display" for r in part)
                else None,
            }
        )
    for k, path in enumerate(proxies):
        rows = read_csv(path)
        mapped = {int(r["pts"]): r for r in rows}
        if len(mapped) != len(rows) or mapped.keys() != set(range(len(first))):
            raise ValueError("only a unique PTS fixture can be used as CLI proxy")
        diffs = [abs(int(mapped[i]["bits"]) - row["bits"]) for i, row in enumerate(first)]
        basic[f"proxy{k}"] = {
            "order_diff": sum(
                int(mapped[i]["frame"]) != row["order"] for i, row in enumerate(first)
            ),
            "qp_diff": sum(int(mapped[i]["qp"]) != row["q"] for i, row in enumerate(first)),
            "bits_diff": sum(b > 0 for b in diffs),
            "bits_l1": sum(diffs),
            "max_abs_bits": max(diffs),
        }
    return dict(basic, groups=groups)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("proxy", nargs="*", type=Path)
    args = cli.parse_args()
    report = summarize(args.root, *args.proxy)
    write_json(args.root / "trace.json", report)
    report.pop("groups")
    print(json.dumps(report))
