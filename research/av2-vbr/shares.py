# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Attribute coded pictures by display identity and delivered payload by IVF packet separately."""

import argparse
import math
from fractions import Fraction
from pathlib import Path
from statistics import fmean

from ablation import join_receipts
from measure import ivf, read_csv, verify_input
from tables import save
from traces import load

REGIONS = ((0, 30), (90, 120), (120, 130))


def series(rows, order, count):
    ordered = sorted(rows, key=lambda x: int(x[order]))
    if [int(x[order]) for x in ordered] != list(range(count)):
        raise ValueError("ambiguous CLI display identity")
    return ordered


def view(stream, receipt, pictures, quality):
    verify_input(stream, receipt["ivf_sha256"])
    n = int(receipt["frames"])
    payload, _ = ivf(
        stream, n, Fraction(receipt["fps"]), (int(receipt["width"]), int(receipt["height"]))
    )
    coded = [int(x["bits"]) for x in pictures]
    y = [float(x["xpsnr_y"]) for x in quality]
    if n != 130 or len(coded) != n or len(y) != n or not all(map(math.isfinite, y)):
        raise ValueError("expected complete finite 130-picture scores")
    if (sum(payload), sum(coded)) != (int(receipt["payload_bits"]), int(receipt["stats_bits"])):
        raise ValueError("mismatched billing")

    def region(i, j):
        return (
            100 * sum(coded[i:j]) / sum(coded),
            100 * sum(payload[i:j]) / sum(payload),
            fmean(y[i:j]),
        )

    return [region(i, j) for i, j in REGIONS]


def compare(root, trial):
    base = read_csv(root / "camera.points.csv")
    join_receipts(base, read_csv(root / "verified.csv"))
    stock = {x["id"]: x for x in base}
    cases = set()
    lookup = {}
    for point in read_csv(root / (trial + ".points.csv")):
        name, arm = point["id"], point["arm"]
        title, k, rate = point["source"], point["keyint"], point["target_kbps"]
        if (
            title not in ("Bayshore", "FourPeople")
            or k not in ("120", "240")
            or point["preset"] != "8"
        ):
            raise ValueError("unexpected title, interval or preset")
        if (arm, name) in cases:
            raise ValueError("duplicated trial")
        cases.add((arm, name))
        kid = "" if k == "120" else "-k240"
        base_id = f"{title}-auto-p8{kid}-r{rate}-2p"
        a = stock[base_id]
        for field in (
            "input_sha256",
            "keys",
            "scorer_sha256",
            "content",
            "threads",
            "passes",
            "target_kbps",
            "fps",
            "depth",
        ):
            if not a[field] or a[field] != point[field]:
                raise ValueError(f"{name} incompatible {field}")
        if base_id not in lookup:
            folder = root / "stock" / "camera"
            stats = series(read_csv(folder / (base_id + ".csv")), "pts", 130)
            lookup[base_id] = view(folder / (base_id + ".ivf"), a, stats, stats)
        folder = root / ("grid" + arm if trial == "grid-report" else trial) / name
        first, last = load(folder)
        scores = series(read_csv(folder / "scores.stdout")[:-1], "index", 130)
        b = view(folder / "out.ivf", point, last, scores)
        total = sum(x["bits"] for x in first)
        for (i, j), (ca, pa, ya), (cb, pb, yb) in zip(REGIONS, lookup[base_id], b, strict=True):
            yield {
                "id": name,
                "trial": arm,
                "source": title,
                "keyint": k,
                "target": rate,
                "base_rate": a["actual_kbps"],
                "trial_rate": point["actual_kbps"],
                "start": i,
                "end": j,
                "probe_pct": 100 * sum(x["bits"] for x in first[i:j]) / total,
                "base_coded_pct": ca,
                "trial_coded_pct": cb,
                "base_packet_pct": pa,
                "trial_packet_pct": pb,
                "base_frame_y": ya,
                "trial_frame_y": yb,
                "delta_frame_y": yb - ya,
            }


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("out", type=Path)
    args = cli.parse_args()
    pairs = [p for trial in ("grid-report", "plan8") for p in compare(args.root, trial)]
    if len(pairs) != 288:
        raise ValueError("incomplete camera grid")
    save(args.out, pairs, list(pairs[0]))
    print(len(pairs), "segments")
