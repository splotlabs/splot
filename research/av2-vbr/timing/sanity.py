# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check the development tile fault and early overspend before any sealed run."""

import argparse
import itertools
from fractions import Fraction
from pathlib import Path

import host
import setup_plan
from frozen import smoke
from native import campaign, digest, ivf, load, rate_metrics, verify_input

INPUTS = dict(
    smoke.SAMPLES, tile="98da33cb2a5b414fc6b651ae3a52ca84407168cdb95c4bd2eafb7ed1d8e710f5"
)


def payload(stream, meta, target):
    count, fps = meta["frames"], Fraction(meta["fps"])
    bits, _ = ivf(stream, count, fps, (meta["width"], meta["height"]))
    budget = 1000 * target * count / fps
    crossing = next((i for i, v in enumerate(itertools.accumulate(bits), 1) if v >= budget), None)
    return dict(rate_metrics(bits, fps, target), exhausts_at=crossing, ivf_sha256=digest(stream))


def check_one(root, binary, decoder, source, kind, content, passes, threads, cpus, known_fault):
    root.mkdir()
    tile = kind == "tile"
    target = 200 if tile else 96
    cmd = [
        binary,
        "encode",
        str(source),
        "--preset",
        "7" if tile else "8",
        "--bitrate",
        str(target),
        "--threads",
        str(threads),
    ]
    cmd += ["--tile-widths", "1,3"] if tile else ["--progress", "off", "--content", content]
    if passes == 2:
        cmd.append("--two-pass")
    stream = root / "out.ivf"
    try:
        campaign.run([*cmd, "-o", "out.ivf"], root, "encode", 1800, cpus)
    except ValueError:
        if (
            known_fault
            and (root / "encode.json").is_file()
            and load(root / "encode.json")["exit"] == 2
            and not stream.exists()
            and "tiles beyond the frame edge" in (root / "encode.stderr").read_text()
        ):
            return {"expected_stock_rejection": True}
        raise
    if known_fault:
        raise ValueError("the designated stock executable did not reproduce the tile rejection")
    meta = campaign.y4m(source)
    result = payload(stream, meta, target)
    campaign.run([binary, "validate", "--strict", "out.ivf"], root, "validate", 300)
    campaign.run(
        [
            binary,
            "decode",
            "--output-format",
            "raw",
            "--threads",
            "1",
            "out.ivf",
            "-o",
            "local.yuv",
        ],
        root,
        "decode",
        300,
    )
    campaign.run(
        [
            decoder,
            "--rawvideo",
            "--threads=1",
            f"--output-bit-depth={meta['depth']}",
            "-o",
            "oracle.yuv",
            "out.ivf",
        ],
        root,
        "avm",
        300,
    )
    length = (
        meta["width"] * meta["height"] * 3 // 2 * meta["frames"] * (2 if meta["depth"] == 10 else 1)
    )
    oracle, local = root / "oracle.yuv", root / "local.yuv"
    if oracle.stat().st_size != length or digest(oracle) != digest(local):
        raise ValueError(f"{root}: independent decoded bytes disagree")
    result["raw_sha256"] = digest(oracle)
    for path in (oracle, local):
        path.unlink()
    return result


def review(rows):
    failures = []
    for key in (
        "tile-explicit-1",
        "moving-auto-1",
        "moving-natural-1",
        "moving-screen-1",
        "zoom10-auto-1",
    ):
        if rows["stock"][key] != rows["candidate"][key]:
            failures.append(f"{key}: changed one-pass stream")
    for n in (1, 2):
        if rows["stock"][f"moving-auto-{n}"]["exhausts_at"] != 22:
            failures.append(f"moving-auto-{n}: stock reproduction differs, investigate")
    opening = rows["candidate"]["moving-auto-2"]
    if opening["abs_error_pct"] > 5 or (
        opening["exhausts_at"] is not None and opening["exhausts_at"] <= 24
    ):
        failures.append("moving-auto-2: bitrate error above 5% or budget exhausted by packet 24")
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", choices=("apple", "intel", "development"))
    parser.add_argument("inputs", type=Path)
    parser.add_argument("stock")
    parser.add_argument("candidate")
    parser.add_argument("avmdec")
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    host.check_environment()
    hardware = host.inventory()
    configs = [setup_plan.placement(hardware, args.profile, budget) for budget in ("1T", "4T")]
    programs = {k: campaign.tool(getattr(args, k)) for k in ("stock", "candidate", "avmdec")}
    if args.profile != "development":
        for path in programs.values():
            host.require_native(path, hardware["os"])
    sources = {k: (args.inputs / f"{k}.y4m").resolve() for k in INPUTS}
    for key, path in sources.items():
        verify_input(path, INPUTS[key])
    hashes = {k: digest(path) for k, path in programs.items()}
    if hashes["stock"] == hashes["candidate"]:
        raise ValueError("a distinct candidate is required")
    root = args.out.resolve()
    root.mkdir()
    rows = {"stock": {}, "candidate": {}}
    campaign.write_json(
        root / "request.json",
        {
            "hardware": hardware,
            "builds": hashes,
            "workers": configs,
            "inputs": INPUTS,
            "profile": args.profile,
            "executables": programs,
        },
    )
    for name, records in rows.items():
        for kind, contents in (
            ("tile", ["explicit"]),
            ("moving", ["auto", "screen", "natural"]),
            ("zoom10", ["auto"]),
        ):
            for mode, count in itertools.product(contents, (1, 2)):
                key = f"{kind}-{mode}-{count}"
                for threads, cpus in configs:
                    result = check_one(
                        root / f"{name}-{key}-{threads}",
                        programs[name],
                        programs["avmdec"],
                        sources[kind],
                        kind,
                        mode,
                        count,
                        threads,
                        cpus,
                        name == "stock" and key == "tile-explicit-2",
                    )
                    if records.setdefault(key, result) != result:
                        raise ValueError(f"{name}-{key}: variation by thread count")
                campaign.write_json(root / "rows.json", rows)
    failures = review(rows)
    campaign.write_json(root / "review.json", {"failures": failures})
    if failures:
        raise SystemExit("Before qualification investigate: " + ", ".join(failures))
    print("Development checks passed. Native qualification requires a separate #3222 approval.")


if __name__ == "__main__":
    main()
