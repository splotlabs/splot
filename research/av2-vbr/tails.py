# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Generate registered development prefixes, reflecting beyond the last source picture."""

import argparse
from pathlib import Path

from campaign import write_json, y4m
from measure import digest, verify_input
from pilot import HOLD, SAMPLES

LENGTHS = (1, 2, 7, 17, 33, 49, 65, 95, 97, 119, 121)


def indices(count, length):
    if count < 2 or not 1 <= length < 2 * count:
        raise ValueError("outside single reflection")
    return [k if k < count else 2 * count - 2 - k for k in range(length)]


def generate(source, sha, name, out):
    verify_input(source, sha)
    meta = y4m(source)
    if (meta["width"], meta["height"], meta["frames"], meta["fps"]) != (192, 128, 96, "30"):
        raise ValueError("registered fixtures only")
    size = 192 * 128 * 3 // 2 * (2 if meta["depth"] == 10 else 1)
    records = []
    with source.open("rb") as file:
        header = file.readline()
        frames = [file.read(size + 6) for _ in range(meta["frames"])]
        if file.read(1) or any(len(f) != size + 6 or not f.startswith(b"FRAME\n") for f in frames):
            raise ValueError("unexpected record framing")
    for n in LENGTHS:
        stem = f"{name}-tail-{n:03}"
        target = out / (stem + ".y4m")
        with target.open("xb") as file:
            file.write(header)
            for k in indices(len(frames), n):
                file.write(frames[k])
        if y4m(target) != dict(meta, frames=n):
            raise ValueError("changed metadata")
        records.append(
            {
                "name": stem,
                "title_id": "moving" if name == "hold" else name,
                "frames": n,
                "split": "dev",
                "input_sha256": digest(target),
                "source_sha256": sha,
            }
        )
    return records


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("lab", type=Path)
    cli.add_argument("stock", type=Path)
    cli.add_argument("out", type=Path)
    args = cli.parse_args()
    args.out.mkdir(parents=True, exist_ok=False)
    results = generate(args.stock / "measured" / "hold.y4m", HOLD, "hold", args.out)
    for name, sha in SAMPLES.items():
        results.extend(generate(args.lab / "inputs" / (name + ".y4m"), sha, name, args.out))
    write_json(args.out / "patterns.json", results)
    print(f"{len(results)} fixtures")
