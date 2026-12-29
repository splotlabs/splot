# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Export verified legacy development runs, including their CRF and CBR controls."""

import argparse
import sys
from fractions import Fraction
from pathlib import Path

from measure import read_csv
from tables import POINTS, save
from traces import load

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str((HERE if (HERE / "long").is_dir() else HERE.parent) / "long"))
import legacy

FIELDS = [
    "arm",
    "case",
    "mode",
    "crf",
    "exe_sha256",
    "avmdec_sha256",
    "frame_score_sha256",
    "peak_kib",
    "coded_kbps",
    "payload_minus_coded",
    "key_q",
    "key_coded_bits",
    "q1_pts",
    "first_31_packet_bits",
    "coded_bits_below_pts31",
    "first_31_coded_bits",
    "coded_psnr_y_cap60",
    "budget1",
    "budget9",
    "budget22",
    "budget31",
    "budget48",
    "budget72",
    "budget96",
    "budget120",
    "first_over",
    "underflows",
    "retries",
    "temporal_exclusion",
]


def shares(bits, reference, frames, fps, target):
    if (
        len(bits) != frames
        or len(reference) != frames
        or any(x <= 0 for x in bits)
        or bits != [8 * x for x in reference]
    ):
        raise ValueError("AVM packet charge mismatch")
    if target is None:
        return {}
    if target <= 0 or frames <= 0 or fps <= 0:
        raise ValueError("invalid duration or target")
    budget = Fraction(1000 * target * frames, 1) / fps
    total = 0
    values = {}
    for i, cost in enumerate(bits, 1):
        total += cost
        if total > budget:
            values.setdefault("first_over", i)
        if i in (1, 9, 22, 31, 48, 72, 96, 120):
            values[f"budget{i}"] = float(total * 100 / budget)
    return values


def export(dest, opts):
    if opts.run or opts.prepare:
        raise ValueError("read-only export")
    review = legacy.audit(opts)
    if (
        review["problems"]
        or not review["points"]
        or any(z["status"] != "reuse" for z in review["points"])
    ):
        raise ValueError(f"incomplete audit {review['problems']}")
    cases = []
    for name, item in review["controls"].items():
        folder = opts.root / "_anchors" / f"{name}-crf{item['crf']}"
        m = legacy.read(folder / "anchor.json")
        cases.append(
            (
                folder,
                m
                | {
                    "id": folder.name,
                    "title_id": name,
                    "split": "dev",
                    "arm": "stock",
                    "mode": "crf",
                },
            )
        )
    for case in review["points"]:
        folder = opts.root / opts.arm / case["id"]
        cases.append((folder, legacy.read(folder / "scored.json") | {"arm": opts.arm}))
    points, windows = [], []
    for folder, m in cases:
        packets = legacy.read(folder / "packets.json")["bits"]
        decoder = [int(r["bytes"]) for r in read_csv(folder / "reference.csv")]
        info = legacy.diagnostics(folder, m, packets)
        target = None if m["mode"] == "crf" else m["target_kbps"]
        if sum(packets) != m["payload_bits"]:
            raise ValueError("payload mismatch")
        if m.get("trace"):
            _, y = load(folder)
            info["retries"] = sum(max(0, z["attempts"] - 1) for z in y)
        prices = shares(packets, decoder, m["frames"], Fraction(m["fps"]), target)
        points.append(m | info | prices)
        for band in info["windows"]:
            windows.append({"arm": m["arm"], "id": m["id"], **band})
        print(
            m["id"],
            round(m["actual_kbps"], 4),
            info["key_q"],
            round(prices.get("budget1", 0), 2),
            prices.get("first_over", "-"),
        )
    save(dest.with_suffix(".points.csv"), points, POINTS + FIELDS)
    save(dest.with_suffix(".windows.csv"), windows, list(windows[0]))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    opt, rest = cli.parse_known_args()
    export(opt.out, legacy.arguments(rest))
