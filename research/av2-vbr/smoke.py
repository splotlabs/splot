# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Prepare a capability run with both depths and both pass counts."""

import argparse
from pathlib import Path

from campaign import write_json

SAMPLES = {
    "moving": "3a0bc06c84529a6510aee19caffe3dae2dc98302bd7abc79a4fb0fae889b437f",
    "zoom10": "5ccaf4d51a3f129face4b4f729cc40e559f276f8f23233fa9ae0cc120b0eaeb6",
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inputs", type=Path)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--cpu", type=int)
    args = parser.parse_args()
    points = {}
    for title, digest in SAMPLES.items():
        for engine, binary, preset in (("svt", "svtav2", 5), ("splot", "splot-stock", 8)):
            for passes in (2, 1):
                points[f"{title}-{engine}-{passes}"] = {
                    "engine": engine,
                    "binary": binary,
                    "preset": preset,
                    "source": str(args.inputs.resolve() / f"{title}.y4m"),
                    "input_sha256": digest,
                    "keyint": 120,
                    "passes": passes,
                    "threads": 1,
                    "cpus": [] if args.cpu is None else [args.cpu],
                    "target_kbps": 96,
                    "timeout": 1800,
                    "title_id": title,
                    "split": "dev",
                    "audit": True,
                }
    write_json(
        args.manifest,
        {
            "points": points,
            "tools": {"splot": "splot-stock", "avmdec": "avmdec", "frame_score": "frame-score"},
        },
    )


if __name__ == "__main__":
    main()
