# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Vary only the moving fixture's initial hold. Keep original display positions."""

import argparse
from pathlib import Path

from campaign import write_json, y4m
from measure import digest, verify_input
from pilot import HOLD, SAMPLES

ONSET = (
    1,
    2,
    7,
    8,
    9,
    16,
    17,
    24,
    32,
    40,
    47,
    48,
    49,
    56,
    57,
    58,
    59,
    64,
    72,
    80,
    87,
    88,
    89,
    94,
    95,
    96,
)


def indices(n):
    if n not in ONSET:
        raise ValueError("unregistered onset")
    return [0] * n + list(range(n, 96))


def generate(lab, output):
    output.mkdir()
    source = lab / "inputs" / "moving.y4m"
    sha = verify_input(source, SAMPLES["moving"])
    info = y4m(source)
    if (info["width"], info["height"], info["depth"], info["frames"], info["fps"]) != (
        192,
        128,
        8,
        96,
        "30",
    ):
        raise ValueError("unexpected source format")
    size = 192 * 128 * 3 // 2 + 6
    with source.open("rb") as file:
        header = file.readline()
        frames = [file.read(size) for _ in range(96)]
        if file.read(1) or any(len(f) != size or not f.startswith(b"FRAME\n") for f in frames):
            raise ValueError("unexpected Y4M framing")
    records = []
    for n in ONSET:
        name = f"onset-{n:02}"
        target = output / (name + ".y4m")
        with target.open("xb") as file:
            file.write(header)
            for i in indices(n):
                file.write(frames[i])
        if n in (1, 48):
            verify_input(target, sha if n == 1 else HOLD)
        if y4m(target) != info:
            raise ValueError("changed metadata")
        records.append(
            {
                "name": name,
                "title_id": "moving",
                "split": "dev",
                "frames": 96,
                "change_at": n,
                "source_sha256": sha,
                "input_sha256": digest(target),
            }
        )
    write_json(output / "patterns.json", records)
    return records


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("lab", type=Path)
    cli.add_argument("out", type=Path)
    args = cli.parse_args()
    print(",".join(r["name"] for r in generate(args.lab, args.out)))
