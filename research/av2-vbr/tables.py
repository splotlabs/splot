# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Export public receipts without machine paths, console output, or media."""

import argparse
import csv
import json
from pathlib import Path

POINTS = [
    "id",
    "title_id",
    "source",
    "content",
    "split",
    "engine",
    "preset",
    "passes",
    "threads",
    "keyint",
    "target_kbps",
    "width",
    "height",
    "depth",
    "frames",
    "fps",
    "keys",
    "payload_bits",
    "stats_bits",
    "missing_bits",
    "actual_kbps",
    "error_pct",
    "abs_error_pct",
    "peak_bits",
    "p95_bits",
    "qmin",
    "qmax",
    "q1_count",
    "coded",
    "non_immediate",
    "show_existing",
    "implicit",
    "xpsnr_y",
    "xpsnr_u",
    "xpsnr_v",
    "xpsnr_611",
    "psnr_y",
    "psnr_u",
    "psnr_v",
    "worst_s_y",
    "worst_at",
    "last_s_y",
    "p95_jump_y",
    "ms_ssim",
    "ssimulacra2",
    "cvvdp",
    "input_sha256",
    "ivf_sha256",
    "raw_sha256",
    "scorer_sha256",
]
CURVES = [
    "title",
    "content",
    "preset",
    "keyint",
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
    "invalid",
]


def save(path, rows, cols):
    def item(k, v):
        if k == "source" and v:
            return Path(v).stem
        if isinstance(v, list):
            return " ".join(map(str, v))
        if isinstance(v, str) and v.startswith(("=", "@", "+", "-")):
            raise ValueError(f"{path} unsafe spreadsheet value in {k}")
        return v

    with path.open("w", newline="") as out:
        writer = csv.DictWriter(out, fieldnames=cols, lineterminator="\n")
        writer.writeheader()
        for row in rows:
            writer.writerow({k: item(k, row.get(k)) for k in cols})


def curves(items):
    for pair in items:
        for metric, score in pair.get(
            "metrics", {"all": {"invalid": pair["invalid"]}} if "invalid" in pair else {}
        ).items():
            yield {**pair, "metric": metric, **score}


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("folder", type=Path)
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    save(
        args.output.with_suffix(".points.csv"),
        [
            {
                "engine": "splot",
                "split": "dev",
                "threads": 1,
                "title_id": "moving" if row["source"] == "hold" else row["source"],
                **row,
            }
            for row in json.loads((args.folder / "payload.json").read_text())
        ],
        POINTS,
    )
    save(
        args.output.with_suffix(".curves.csv"),
        curves(json.loads((args.folder / "curves.json").read_text())),
        CURVES,
    )
