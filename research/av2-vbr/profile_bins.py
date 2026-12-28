# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Summarize exclusive gprofng CPU samples. Inlined and libc costs can be ambiguous."""

import argparse
import csv
import re
from collections import Counter
from pathlib import Path

RULES = {
    "allocation": r"^(?:malloc|calloc|realloc|free|posix_memalign)|::(?:alloc|dealloc|try_allocate_in|grow_amortized)\b",
    "sync": r"futex|pthread|::(?:mutex|condvar|semaphore|yield_now|park|unpark)\b|splot_parallel::",
    "libc unclassified": r"libc\.so|memmove|memset|memcpy",
    "resize": r"::(?:resize|resample)",
    "quality reduction": r"::Quality>|::(?:psnr|xpsnr|sse)::(?:[a-z_]*(?:quality|score|sse|plane|log10|psnr|error))",
    "activity and AQ": r"::(?:Activity|activity|xpsnr|aq)\b",
    "lookahead and TPL": r"::(?:lookahead|tpl|scene|gop|temporal_filter|classifier)\b",
    "prediction and motion": r"::(?:motion|predict\w*|sad\w*|intra_pred\w*|subpel_mc|satd\w*|me)\b",
    "reconstruction": r"::(?:reconstruct\w*|inverse_transform|dequant\w*|deblock|cdef|restoration)\b",
    "residual and entropy": r"::(?:tcq|coeff\w*|residual\w*|forward_transform|quant\w*|tx_search|cdf\w*|entropy|tile_writer)\b",
    "partition and mode search": r"::(?:fast_md|rd|mode_decision|partition)\b",
}


def scan(root):
    hashes = [line.split()[0] for line in (root / "digests").read_text().splitlines()]
    if len(hashes) != 4 or any(not re.fullmatch("[0-9a-f]{64}", s) for s in hashes):
        raise ValueError(f"{root}: missing profile receipts")
    counts = Counter()
    total = None
    for line in (root / "functions.txt").read_text().splitlines():
        parts = line.split(maxsplit=4)
        if len(parts) != 5 or not re.fullmatch(r"\d+\.\d+", parts[0]):
            continue
        name = parts[4]
        if name == "<Total>":
            if total is not None:
                raise ValueError("unexpected second profile")
            total = float(parts[0])
            continue
        group = next((k for k, v in RULES.items() if re.search(v, name, re.IGNORECASE)), "other")
        counts[group] += float(parts[0])
    if not total or abs(counts.total() / total - 1) > 0.05:
        raise ValueError(f"{root}: {counts.total()} seconds do not reconcile with {total}")
    for group in [*RULES, "other"]:
        yield [
            root.name,
            *hashes,
            group,
            f"{total:.3f}",
            f"{counts[group]:.3f}",
            f"{100 * counts[group] / total:.2f}",
        ]


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    cli.add_argument("profiles", type=Path, nargs="+")
    args = cli.parse_args()
    rows = [row for folder in args.profiles for row in scan(folder)]
    with args.out.open("w", newline="") as out:
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow(
            ["profile", "exe_sha256", "input_sha256", "ivf_sha256", "stats_sha256", "category", "total_s", "exclusive_s", "pct"]
        )
        writer.writerows(rows)
