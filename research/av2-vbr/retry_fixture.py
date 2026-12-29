# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Exercise the independent retry reader with the repository's costly-grain unit test."""

import argparse
import re
from pathlib import Path

import attempts
import campaign
import pilot
from measure import digest

FROZEN = "abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a"
ROWS = "4d4bbd7681de2a582a68b80e420437fcf77d7ea92fbab7c9b8fef3c49df54732"
SOURCE = "87ec6816bf92da8426b14ca29ebcdb98d143770cf2047cff8977cf1f05b378b3"


def write_grain(path):
    with path.open("xb") as file:
        file.write(b"YUV4MPEG2 W192 H128 F30:1 Ip A1:1 C420jpeg\n")
        for t in range(30):
            file.write(b"FRAME\n")
            shift = 31 if t < 9 else 26
            for count in (192 * 128, 96 * 64, 96 * 64):
                file.write(
                    bytes(
                        100 + (((k + 7919 * t) * 2654435761 & 0xFFFFFFFF) >> shift)
                        for k in range(count)
                    )
                )


def overrides(base):
    src = base / "crates/splot-encode/src/test_support.rs"
    if digest(src) != ROWS:
        raise ValueError("use the frozen preset rows")
    rows = (
        src.read_text()
        .split("const TOOL_ROWS:", 1)[1]
        .split(" = [", 1)[1]
        .split("\n];", 1)[0]
    )
    matches = re.findall(r'\(\s*"([a-z0-9_]+)",\s*\[([^\]]+)\]', rows)
    if len(matches) != 64 or len({name for name, _ in matches}) != 64:
        raise ValueError("use the frozen preset rows")
    settings = {}
    for name, vector in matches:
        values = re.findall(r'"([^"]+)"', vector)
        if len(values) == 1 and vector.strip().endswith("; 5"):
            values *= 5
        if len(values) != 5:
            raise ValueError("unknown preset column")
        settings[name] = values[3]
    settings["bitrate_mini_gop_size"] = "8"
    return [arg for k, v in settings.items() for arg in ("--preset-set", f"{k}={v}")]


def audit(base, dest, binding, executable):
    flags = overrides(base)
    dest.mkdir()
    path = (dest / "costly-grain.y4m").resolve()
    write_grain(path)
    probe = attempts.latency.binding(binding)
    if digest(path) != SOURCE or probe["source"]["revision"] != FROZEN:
        raise ValueError("unexpected input or build")
    for p, wasted in ((1, 37808), (2, 52800)):
        folder = dest / f"grain-{p}"
        job = {
            "id": folder.name,
            "engine": "splot",
            "source": str(path),
            "input_sha256": digest(path),
            "preset": 9,
            "threads": 1,
            "target_kbps": 20,
            "keyint": 120,
            "passes": p,
            "extra": flags,
            "split": "dev",
            "title_id": "costly-grain",
            "binary": executable,
            "content": "auto",
            "timeout": 300,
            "cpus": [0],
            "audit": True,
        }
        campaign.point(job, folder, pilot.TOOLS)
        params, score = attempts.latency.recorded_point(folder)
        counts = attempts.capture(folder, params, score, probe)
        if counts != attempts.capture(folder, params, score, probe):
            raise ValueError("retry replay changed")
        print(folder.name, score["ivf_sha256"], counts, flush=True)
        observed = tuple(
            counts[k]
            for k in ("retries", "max_retries", "discarded_bits", "display_bits")
        )
        if observed != (1, 1, wasted, 560):
            raise ValueError("unexpected attempts for the frozen fixture")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("base", type=Path)
    cli.add_argument("dest", type=Path)
    cli.add_argument("binding", type=Path)
    cli.add_argument("--binary", default="splot-stock")
    args = cli.parse_args()
    audit(args.base, args.dest, args.binding, args.binary)
