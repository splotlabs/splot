# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Run a small development diagnostic. This script cannot run sealed titles or publish timings."""

import argparse
import itertools
import json
import os
import re
from pathlib import Path

from campaign import point, tool, write_json
from measure import digest
from smoke import SAMPLES
from traces import summarize

CAMERA = {
    "Bayshore": "716544b19e902586d4d309a8478456cc6d92937d02333123e7c0012c66076bc7",
    "BlueSky": "e958377ab3eed5d3265e4fca7b6054ff09e4b46d132d8b9c5f685eaa3f8b18b5",
    "FourPeople": "b57577fedb9a83a05ca69376b38c120f927e851482c99a29f016282347cfd9f3",
}
HOLD = "1e0fb93e4d9cc4635e01a326a1385ff93db7c8d6375f2eccef23816ec8f7ad88"
TOOLS = {"splot": "splot-stock", "avmdec": "avmdec", "frame_score": "frame-score"}
RAW = {
    "Minecraft": (
        "MINECRAFT_1080p_60_8bit.y4m",
        "0e559cd17d641e9e43b547ad61e7f7176412ddc9a9db9de9ac2cd5fce5edb2b5",
        "dev",
    ),
    "ParkJoy": (
        "ParkJoy_480x270_50.y4m",
        "61bcf5d853f548bfdf75e5925582b9ef95ad1e60e9792bf4e0bb275c024d3826",
        "cal",
    ),
    "SparksElevator": (
        "SparksElevator_480x270p_5994_10bit.y4m",
        "f40e8b7b3ee6597a2ec7e9d71a67255da6ec4e1f7864ed5ab0c1dcb539c366d7",
        "cal",
    ),
    "RedKayak": (
        "RedKayak_360_2997.y4m",
        "01f2123abceaff05e2cf4ff945db331bce36d8f787e213d67094f37a2f5b2ac9",
        "dev",
    ),
}


def source(args, title):
    if title in RAW and args.masters:
        filename, sha, split = RAW[title]
        return args.masters / filename, sha, title, split
    if title in SAMPLES:
        return (args.lab / "inputs" / (title + ".y4m"), SAMPLES[title], title, "dev")
    if title in CAMERA:
        return (args.stock / "camera" / (title + ".y4m"), CAMERA[title], title, "dev")
    if title == "hold":
        return args.stock / "measured" / "hold.y4m", HOLD, "moving", "dev"
    if args.patterns:
        for record in json.loads((args.patterns / "patterns.json").read_text()):
            if title == record["name"] and record["split"] in ("cal", "dev"):
                return (
                    args.patterns / (title + ".y4m"),
                    record["input_sha256"],
                    record["title_id"],
                    record["split"],
                )
    raise ValueError(f"unregistered diagnostic {title}")


def numbers(v):
    return [int(x) for x in v.split(",")]


def matrix(args):
    for title, preset, n, passes, content, k in itertools.product(
        args.titles.split(","),
        args.presets,
        args.threads,
        args.passes,
        args.content.split(","),
        args.keyint,
    ):
        src, sha, original, split = source(args, title)
        if not re.fullmatch(r"[a-zA-Z0-9_-]+", title) or content not in (
            "auto",
            "natural",
            "screen",
        ):
            raise ValueError("invalid pilot")
        levels = [250, 500, 1000, 2000] if title in CAMERA or title in RAW else [48, 96, 192, 384]
        if title == "Minecraft":
            levels = [801, 2868, 11175, 35966]
        for rate in args.rates or levels:
            ident = f"{title}-{content}-p{preset}-r{rate}-{passes}p-k{k}-t{n}"
            params = {
                "id": ident,
                "engine": "splot",
                "binary": args.binary,
                "source": str(src.resolve()),
                "input_sha256": sha,
                "split": split,
                "title_id": original,
                "preset": preset,
                "passes": passes,
                "content": content,
                "target_kbps": rate,
                "keyint": k,
                "threads": n,
                "extra": args.extra,
                "trace": args.trace,
                "experiment": args.env,
                "timeout": 3600,
            }
            yield ident, params, title


def run(args):
    root = args.out.resolve()
    root.mkdir(exist_ok=True, parents=True)
    for k in os.environ:
        if k.startswith("SPLOT_RND_") or k == "SPLOT_OBSERVE":
            raise ValueError(f"please specify {k} explicitly")
    for k, v in args.env.items():
        if not k.startswith("SPLOT_RND_"):
            raise ValueError("only private experimental parameters allowed")
        os.environ[k] = v
    binary_hash = digest(tool(args.binary))
    for key, p, title in matrix(args):
        directory = root / key
        if args.trace:
            if p["passes"] != 2:
                raise ValueError("cannot join a single pass")
            os.environ["SPLOT_OBSERVE"] = str(directory / "trace.csv")
        existing = directory / "scored.json"
        if existing.exists():
            row = json.loads(existing.read_text())
            if (
                row["exe_sha256"] != binary_hash
                or digest(directory / "out.ivf") != row["ivf_sha256"]
                or any(row[k] != v for k, v in p.items())
            ):
                raise ValueError("ambiguous reuse")
        else:
            row = point(p, directory, TOOLS)
        if args.trace:
            proxies = []
            if title in CAMERA and not args.extra and p["content"] == "auto":
                name = f"{title}-auto-p{p['preset']}-proxy.csv"
                proxies = [
                    d / "camera" / name
                    for d in (args.lab / "results", args.stock)
                    if (d / "camera" / name).exists()
                ]
            result = summarize(directory, *proxies)
            write_json(directory / "trace.json", result)
        if args.stock_check:
            base = args.stock / ("camera" if title in CAMERA else "measured")
            check = base / (key.split("-k")[0] + ".ivf")
            if digest(check) != row["ivf_sha256"]:
                raise ValueError(f"stream mismatch vs {check}")
        print(
            key,
            round(row["actual_kbps"], 4),
            round(row["xpsnr_y"], 5) if row.get("xpsnr_y") else "-",
            row["peak_kib"],
            row["ivf_sha256"][:12],
            flush=True,
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("binary")
    parser.add_argument("titles")
    parser.add_argument("--lab", type=Path, default=Path(os.environ.get("LAB", ".")))
    parser.add_argument("--stock", type=Path, default=Path(os.environ.get("RUN", ".")) / "stock")
    parser.add_argument("--patterns", type=Path)
    parser.add_argument("--masters", type=Path)
    parser.add_argument("--presets", type=numbers, default=[8])
    parser.add_argument("--rates", type=numbers)
    parser.add_argument("--threads", type=numbers, default=[1])
    parser.add_argument("--passes", type=numbers, default=[2])
    parser.add_argument("--keyint", type=numbers, default=[120])
    parser.add_argument("--trace", action="store_true")
    parser.add_argument("--stock-check", action="store_true")
    parser.add_argument(
        "--env", type=lambda s: dict(v.split("=", 1) for v in s.split(",")), default={}
    )
    parser.add_argument("--content", default="auto")
    parser.add_argument("--extra", nargs=argparse.REMAINDER, default=[])
    run(parser.parse_args())
