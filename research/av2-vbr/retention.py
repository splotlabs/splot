# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check per-picture allocation and lifetime on deterministic 1, 30 and 300 s titles."""

import argparse
import json
import os
import re
from fractions import Fraction
from pathlib import Path

from campaign import run, tool, write_json
from measure import digest, ivf
from traces import load


def generate(path, seconds):
    with path.open("xb") as f:
        f.write(b"YUV4MPEG2 W64 H64 F30:1 Ip A1:1 C420jpeg\n")
        for i in range(30 * seconds):
            x = abs(i % 96 - 48)
            y = abs(i % 64 - 32)
            luma = bytearray([48]) * 4096
            for line in range(y, y + 12):
                off = line * 64 + x
                luma[off : off + 12] = bytes([204]) * 12
            f.write(b"FRAME\n" + luma + bytes([128]) * 2048)
    return digest(path)


def check(folder, source, seconds, sha, binary, threads, trace):
    folder.mkdir()
    n = seconds * 30
    params = {
        "frames": n,
        "fps": "30",
        "input_sha256": sha,
        "binary": binary,
        "seconds": seconds,
        "threads": threads,
        "trace": trace,
        "exe_sha256": digest(tool(binary)),
    }
    if trace:
        os.environ["SPLOT_OBSERVE"] = str(folder / "trace.csv")
    try:
        job = run(
            [
                tool(binary),
                "encode",
                str(source),
                "-o",
                "out.ivf",
                "--two-pass",
                "--preset",
                "10",
                "--progress",
                "off",
                "--bitrate",
                "32",
                "--threads",
                str(threads),
            ],
            folder,
            "encode1",
            1800,
        )
    finally:
        os.environ.pop("SPLOT_OBSERVE", None)
    bits, _ = ivf(folder / "out.ivf", n, Fraction(30), (64, 64))
    params.update(
        ivf_sha256=digest(folder / "out.ivf"), peak_kib=job["peak_kib"], payload_bits=sum(bits)
    )
    write_json(folder / "encoded.json", params)
    run(
        [tool("splot-stock"), "validate", "--strict", str(folder / "out.ivf")],
        folder,
        "strict",
        1200,
    )
    hashes = []
    for label, cmd in (
        ("oracle", [tool("avmdec"), "--rawvideo", "--threads=1"]),
        ("decoder", [tool("splot-stock"), "decode", "--output-format", "raw", "--threads", "1"]),
    ):
        raw = folder / (label + ".yuv")
        run([*cmd, "-o", str(raw), str(folder / "out.ivf")], folder, label, 1200)
        if raw.stat().st_size != n * 6144:
            raise ValueError(f"{label} bad output count")
        hashes.append(digest(raw))
        raw.unlink()
    if hashes[0] != hashes[1]:
        raise ValueError("decoder disagreement")
    params["raw_sha256"] = hashes[0]
    if trace:
        load(folder)
        stats = [
            list(map(int, m))
            for m in re.findall(
                r"analysis-record pass=(\d+) count=(\d+) size=(\d+) capacity=(\d+) growths=(\d+) billed=\d+",
                (folder / "encode1.stderr").read_text(),
            )
        ]
        if len(stats) != 2 or any(r[1] != n or r[2] > 64 or r[3] < n for r in stats):
            raise ValueError("observation storage mismatch")
        params["arrays"] = stats
    write_json(folder / "result.json", params)
    return params


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    cli.add_argument("binary")
    cli.add_argument("--anchor", default="splot-9915")
    cli.add_argument("--threads", nargs="+", type=int, default=[1, 4])
    cli.add_argument("--seconds", nargs="+", type=int, choices=(1, 30, 300), default=[1, 30, 300])
    args = cli.parse_args()
    if any(k.startswith("SPLOT_RND_") or k == "SPLOT_OBSERVE" for k in os.environ):
        raise ValueError("unclean environment")
    root = args.out.resolve()
    root.mkdir(exist_ok=True, parents=True)
    for seconds in args.seconds:
        src = root / f"motion-{seconds}.y4m"
        regen = src.with_suffix(".new")
        sha = generate(regen, seconds)
        if src.exists() and digest(src) != sha:
            raise ValueError("changed input")
        regen.replace(src)
        hashes = set()
        for workers in args.threads:
            for label, binary, trace in (
                ("stock", args.anchor, False),
                ("normal", args.binary, False),
                ("observe", args.binary, True),
            ):
                folder = root / f"{seconds}s-{workers}t-{label}"
                if (folder / "result.json").exists():
                    row = json.loads((folder / "result.json").read_text())
                    if (
                        row["input_sha256"] != sha
                        or row["exe_sha256"] != digest(tool(binary))
                        or row["ivf_sha256"] != digest(folder / "out.ivf")
                    ):
                        raise ValueError("ambiguous reuse")
                else:
                    row = check(folder, src, seconds, sha, binary, workers, trace)
                hashes.add((row["ivf_sha256"], row["raw_sha256"]))
                print(
                    folder.name,
                    row["peak_kib"],
                    row["ivf_sha256"][:12],
                    row.get("arrays", ""),
                    flush=True,
                )
                if len(hashes) != 1:
                    raise ValueError("trace or thread difference")
