# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


"""Compare predicted ratios of marginal luma distortion reduction with held rate secants."""

import argparse
import math
from fractions import Fraction
from pathlib import Path
from statistics import mean

from ablation import join_receipts
from marginal import CUT, LENGTH, RATES, distortion
from measure import digest, ivf, read_csv, verify_input
from pilot import CAMERA
from tables import save


def samples(path, price):
    rows = sorted(read_csv(path), key=lambda r: int(r["pts"]))
    if [int(r["pts"]) for r in rows] != list(range(LENGTH)):
        raise ValueError("coverage")
    if price and any(int(r["qp"]) != 128 for r in rows):
        raise ValueError("expected constant-q probe")
    return [int(r["bits"]) for r in rows], [float(r["xpsnr_y"]) for r in rows]


def compare(source, first, center, last):
    b, score = source
    ratio = sum(b[CUT:]) / sum(b[:CUT])
    length = (LENGTH - CUT) / CUT
    error = distortion(score[CUT:]) / distortion(score[:CUT])

    def slope(a, b):
        x = sum(last[0][a:b]) - sum(first[0][a:b])
        y = distortion(first[1][a:b]) - distortion(last[1][a:b])
        return y / x if x > 0 and y > 0 else None

    early, late = slope(0, CUT), slope(CUT, LENGTH)
    observed = late / early if early and late else None
    base = sum(center[0][CUT:]) / sum(center[0][:CUT])
    rules = {
        "bits": ratio,
        "duration": math.sqrt(ratio * length),
        "quality": math.sqrt(ratio * error),
    }
    values = {
        "prefix_gain": early,
        "tail_gain": late,
        "gain_ratio": observed,
        "actual_tail_pct": 100 * base / (1 + base),
    }
    for label, allocation in rules.items():
        guess = (allocation / base) ** 2
        values[label + "_tail_pct"] = 100 * allocation / (1 + allocation)
        values[label + "_marginal"] = guess
        values[label + "_log_error"] = (
            abs(math.log(guess / observed)) if observed else None
        )
        values[label + "_direction"] = (
            ((guess > 1) == (observed > 1)) if observed else None
        )
    return values


def run(folder, bank):
    scores = read_csv(bank / "camera.points.csv")
    join_receipts(scores, read_csv(bank / "verified.csv"))
    points = {r["id"]: r for r in scores}
    for title in sorted(CAMERA):
        for preset in (5, 8, 10):
            base = f"{title}-auto-p{preset}"
            prices = folder / (base + "-proxy.csv")
            source = samples(prices, True)
            sweep = {}
            hashes = {}
            for rate in RATES:
                name = f"{base}-r{rate}-2p"
                row = points[name]
                stream = folder / (name + ".ivf")
                verify_input(stream, row["ivf_sha256"])
                if row["keys"] != "0 120" or row["input_sha256"] != CAMERA[title]:
                    raise ValueError("unverified sequence")
                stats = folder / (name + ".csv")
                coded, y = samples(stats, False)
                bits, _ = ivf(
                    stream,
                    LENGTH,
                    Fraction(row["fps"]),
                    (int(row["width"]), int(row["height"])),
                )
                if sum(coded) != int(row["stats_bits"]) or sum(bits) != int(
                    row["payload_bits"]
                ):
                    raise ValueError("payload")
                if (
                    abs(
                        -20 * math.log10(distortion(y) / LENGTH) - float(row["xpsnr_y"])
                    )
                    > 0.00006
                ):
                    raise ValueError("quality outside logged precision")
                sweep[rate] = (bits, y)
                hashes[rate] = digest(stats)
            for i, rate in enumerate(RATES[1:-1], 1):
                rates = RATES[i - 1 : i + 2]
                yield {
                    "title": title,
                    "preset": preset,
                    "target": rate,
                    "price_sha256": digest(prices),
                    "statistics_sha256": " ".join(hashes[r] for r in rates),
                    **compare(source, *(sweep[r] for r in rates)),
                }


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("folder", type=Path)
    cli.add_argument("bank", type=Path)
    cli.add_argument("out", type=Path)
    args = cli.parse_args()
    rows = list(run(args.folder, args.bank))
    save(args.out, rows, list(rows[0]))
    valid = [r for r in rows if r["gain_ratio"] is not None]
    print(len(valid), "of", len(rows))
    for label in ("bits", "duration", "quality"):
        print(
            label,
            mean(r[label + "_log_error"] for r in valid),
            sum(r[label + "_direction"] for r in valid),
        )
