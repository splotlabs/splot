# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Recheck the frozen lab CSVs against local packets and the display order in strict decodes."""

import argparse
import collections
import json
import math
import subprocess
import tempfile
from fractions import Fraction
from functools import lru_cache
from pathlib import Path

from campaign import inspect, tool, write_json, y4m
from measure import add_weighted, digest, ivf, rate_metrics, read_csv, verify_input
from pilot import CAMERA, HOLD
from report import rd_pair
from smoke import SAMPLES

FILES = (
    "camera/vectors",
    "camera/keyint",
    "camera/default_preset",
    "measured/summary",
    "measured/controls",
)
IDENTITIES = {**SAMPLES, **CAMERA, "hold": HOLD}


@lru_cache(maxsize=32)
def source_info(file, sha):
    verify_input(file, sha)
    return y4m(file)


@lru_cache(maxsize=4)
def scorer_digest(binary):
    return digest(binary)


def audit(data, file, binary, folder):
    name = data["id"]
    stream = file.parent / (name + ".ivf")
    clip = data["source"]
    src = file.parent / (clip + ".y4m")
    expected = IDENTITIES[clip]
    verify_input(stream, data["ivf_sha256"])
    meta = source_info(src, expected)
    if meta["frames"] != int(data["frames"]):
        raise ValueError(f"{name} incomplete input")
    fps = Fraction(meta["fps"])
    bits, _ = ivf(stream, meta["frames"], fps, (meta["width"], meta["height"]))
    actual = rate_metrics(bits, fps, int(data["target_kbps"]))
    if bits != list(map(int, stream.with_suffix(".sizes").read_text().split())):
        raise ValueError(f"{name} inconsistent packet sizes")
    if len(bits) * 12 + 32 + sum(bits) // 8 != int(data["file_bytes"]) or sum(bits) != int(
        data["payload_bits"]
    ):
        raise ValueError(f"{name} unexpected IVF framing")
    if (
        abs(actual["actual_kbps"] - float(data["actual_kbps"])) > 1e-8
        or abs(actual["error_pct"] - float(data["error_pct"])) > 5.01e-7
    ):
        raise ValueError(f"{name} rate mismatch")
    stats = read_csv(stream.with_suffix(".csv"))
    coded = sum(int(r["bits"]) for r in stats)
    if coded != int(data["stats_bits"]) or sum(bits) < coded:
        raise ValueError(f"{name} invalid coded frame sizes")
    cache = folder / (name + ".json")
    if cache.exists():
        saved = json.loads(cache.read_text())
        if saved["ivf_sha256"] != data["ivf_sha256"] or saved["scorer_sha256"] != scorer_digest(
            binary
        ):
            raise ValueError(f"{name} stale measurements")
        return saved
    subprocess.run([binary, "validate", "--strict", stream], capture_output=True, check=True)
    with tempfile.TemporaryDirectory() as td:
        path = Path(td) / "info.json"
        with path.open("w") as out:
            subprocess.run([binary, "inspect", "--json", stream], stdout=out, check=True)
        info = inspect(path)
    if info["immediate"] + info["implicit"] != meta["frames"]:
        raise ValueError(f"{name} wrong display count")
    row = add_weighted(
        {
            **data,
            **meta,
            **actual,
            **info,
            "input_sha256": expected,
            "scorer_sha256": scorer_digest(binary),
            "keyint": 240 if "k240" in name else 120,
            "missing_bits": sum(bits) - coded,
            "target_kbps": int(data["target_kbps"]),
            "stats_bits": coded,
        }
    )
    for key in ["xpsnr_y", "xpsnr_u", "xpsnr_v", "psnr_y", "psnr_u", "psnr_v"]:
        row[key] = float(row[key])
        if not math.isfinite(row[key]):
            row[key] = None
            row["saturated"] = True
    write_json(cache, row)
    return row


def compare(rows):
    groups = collections.defaultdict(lambda: [[], []])
    for row in rows:
        key = (row["source"], row["content"], int(row["preset"]), row["keyint"])
        groups[key][int(row["passes"]) - 1].append(row)
    summaries = []
    for key, pair in sorted(groups.items()):
        title, content, preset, keyint = key
        try:
            if len(pair[0]) != 4:
                raise ValueError("incomplete ladder")
            result = rd_pair(*pair, metrics=("xpsnr_y", "xpsnr_611", "psnr_y"))
        except ValueError as err:
            result = {"invalid": str(err)}
        summaries.append(
            {"title": title, "content": content, "preset": preset, "keyint": keyint, **result}
        )
    return summaries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--files", nargs="+", default=FILES, choices=FILES)
    parser.add_argument("--binary", default="splot-stock")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    results = []
    for k in args.files:
        file = args.stock / (k + ".csv")
        for item in read_csv(file):
            row = audit(item, file, tool(args.binary), args.out)
            results.append(row)
        print(k, len(results), "verified", flush=True)
    if len({p["id"] for p in results}) != len(results):
        raise ValueError("repeated lab point")
    counts = dict(zip(FILES, (48, 16, 24, 96, 8), strict=True))
    if len(results) != sum(counts[f] for f in args.files):
        raise ValueError("missing lab point")
    data = compare(results)
    write_json(args.out / "curves.json", data)
    write_json(args.out / "payload.json", results)
    for r in data:
        summary = []
        for metric in ("xpsnr_y", "xpsnr_611"):
            m = r.get("metrics", {}).get(metric, {})
            summary.append(
                f"{m['pchip']:+.3f}/{m['cubic']:+.3f}" + ("*" if m["crossing"] else "")
                if "pchip" in m
                else m.get("invalid", r.get("invalid"))
            )
        print(
            *(r[k] for k in ("title", "content", "preset", "keyint")),
            *summary,
            round(r.get("test", {}).get("worst_abs", 0), 3),
        )
    print("omitted bits", sum(r["missing_bits"] for r in results))
    print(
        "distribution",
        collections.Counter((p["missing_bits"], p["show_existing"]) for p in results),
    )


if __name__ == "__main__":
    main()
