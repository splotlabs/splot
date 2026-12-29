# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Verify the additional, unedited 176x144 development sequences before pilot.py."""

import argparse
from pathlib import Path

from campaign import write_json, y4m
from measure import verify_input

SOURCES = {
    "highway_qcif": (
        2000,
        "19929592227c8062c39fcf6025d01f8f3cd20134b91a71b23f2c6dd34ae29d52",
        "015eb44a3014372534b7b5c82dc63e77275c4b44a9430267db1e759b8343589c",
    ),
    "bridge_close_qcif": (
        2001,
        "ec9cf26b71b11213bb789e093633184584d61e6ee9d3eb4ac274e46a47c96b30",
        "8da0d8e6c168bdf5774854eecdb051785e75b9aa628d0ea0112dff2b5ab8b3ce",
    ),
    "bridge_far_qcif": (
        2101,
        "94614c47612be26275b4d4277e5881d80bbad7bfeea6e6d1d5d8ad19064667b5",
        "80cd6340d43f77a6e2b68948a087bad46303b77c7927efcc6baf777ab07d6217",
    ),
}


def verify(root):
    records = []
    for name, (n, sha, raw) in SOURCES.items():
        path = root / (name + ".y4m")
        verify_input(path, sha)
        meta = y4m(path, raw=True)
        if meta != {
            "width": 176,
            "height": 144,
            "depth": 8,
            "fps": "30000/1001",
            "frames": n,
            "chroma": "420",
            "full_range": False,
            "raw_sha256": raw,
        }:
            raise ValueError(f"{name}: wrong video properties or raw planes")
        records.append(
            {
                **meta,
                "name": name,
                "title_id": name.removesuffix("_qcif"),
                "input_sha256": sha,
                "split": "dev",
                "url": "https://media.xiph.org/video/derf/y4m/" + path.name,
            }
        )
    return records


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("inputs", type=Path)
    folder = cli.parse_args().inputs
    dest = folder / "patterns.json"
    if dest.exists():
        cli.error("use an unregistered copy of the development inputs")
    write_json(dest, verify(folder))
