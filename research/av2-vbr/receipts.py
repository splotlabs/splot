# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Validate all decoder receipts from the reproduction and export one digest per stream."""

import argparse
import re
from pathlib import Path

from measure import read_csv
from tables import save


def validate(points, decodes):
    by_id = {r["id"]: r for r in points}
    if len(points) != len(by_id) or len(points) != len(decodes):
        raise ValueError("ambiguous decoder receipts")
    for row in decodes:
        meta = by_id.pop(row["id"])
        width, height, depth, n = (int(meta[k]) for k in ("width", "height", "depth", "frames"))
        size = (
            n * (width * height + 2 * ((width + 1) // 2) * ((height + 1) // 2)) * (1 + (depth > 8))
        )
        if (
            row["splot_bytes"] != str(size)
            or row["avm_bytes"] != str(size)
            or row["equal"] != "True"
            or row["splot_sha256"] != row["avm_sha256"]
            or not re.fullmatch("[0-9a-f]{64}", row["avm_sha256"])
        ):
            raise ValueError(f"{row['id']} raw decode mismatch")
        yield {
            "id": row["id"],
            "ivf_sha256": meta["ivf_sha256"],
            "raw_sha256": row["avm_sha256"],
            "bytes": size,
            "frames": n,
        }


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("stock", type=Path)
    cli.add_argument("folder", type=Path)
    args = cli.parse_args()
    pts = [
        row
        for prefix in ("camera", "stress")
        for row in read_csv(args.folder / (prefix + ".points.csv"))
    ]
    raw = [
        row
        for ident in ("verify", "verifyp5", "verifykey")
        for row in read_csv(args.stock / (ident + ".csv"))
    ]
    rows = list(validate(pts, raw))
    if len(rows) != 192 or sum(r["frames"] for r in rows) != 21424:
        raise ValueError("incomplete reproduction")
    save(args.folder / "verified.csv", rows, ["id", "ivf_sha256", "raw_sha256", "bytes", "frames"])
    print(len(rows), sum(r["frames"] for r in rows), sum(r["bytes"] for r in rows))
