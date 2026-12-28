# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Encode natural and screen clips with the CLI and check them with AVM (CONF-AVM-DIFF-HARNESS).

The sources are decoded EwoutH samples, so the check needs no other downloads. Each
stream carries the hash of every encoder reconstruction. AVM and `splot decode` must
accept the stream, confirm every hash, and write the same samples.
"""

import argparse
import concurrent.futures
import filecmp
import os
import pathlib
import subprocess
import sys
import tempfile
import time

SKY = "BlueSky_360p25_v2_qp110_130f.ivf"
PEOPLE = "FourPeople_480x270_60_qp110_130f.ivf"
VERTICAL = "Vertical_Bayshore_270x480_2997_qp110_130f.ivf"
HD_10BIT = "RitualDance_1920x1080_60fps_10bit_420_qp160_120f.ivf"
SCREEN = "SceneComposition_1_screen_qp135_130f.ivf"

# (sample, frames, `splot encode` flags), longest encode first. Presets 0 to 2 are too slow for CI.
CASES = [
    (SCREEN, 9, "--preset 9"),
    (SKY, 33, "--preset 6"),
    (SCREEN, 3, "--preset 6"),
    (HD_10BIT, 5, "--preset 8 --tiles 2x1"),
    (SKY, 2, "--preset 3"),
    (SKY, 33, "--preset 9 --tune vq"),
    (SKY, 33, "--preset 8 --keyint 12"),
    (SKY, 5, "--preset 4"),
    (VERTICAL, 33, "--preset 8 --tiles 2x2 --tile-groups 2 --fast-decode"),
    (SKY, 9, "--preset 5"),
    (SKY, 17, "--preset 7 --tune ssim"),
    (SKY, 33, "--preset 8 --crf 40 --preset-set xpsnr_aq=50"),
    (SKY, 65, "--preset 10"),
    (SKY, 12, "--preset 6 --crf 32 --preset-set switch_frames=1 --preset-set switch_type=0"),
    (SKY, 3, "--preset 8 --lossless"),
    (PEOPLE, 33, "--preset 8 --rc cbr --bitrate 300 --low-delay"),
    (PEOPLE, 33, "--preset 7 --two-pass --bitrate 200 --output-format annexb"),
    (PEOPLE, 17, "--preset 6 --crf 50 --multi-frame-header"),
    (VERTICAL, 17, "--preset 6 --film-grain"),
]
TIMEOUT_SECONDS = 240


def run(*command):
    command = [str(part) for part in command]
    result = subprocess.run(command, capture_output=True, text=True, timeout=TIMEOUT_SECONDS)
    if result.returncode != 0:
        raise RuntimeError(f"exit {result.returncode}: {' '.join(command)}\n{result.stdout}{result.stderr}")
    return result.stderr


def decode_source(splot, samples, work, sample):
    """Writes the frames that the cases need and returns the raw size of one frame."""
    frames = max(count for name, count, _ in CASES if name == sample)
    source = work / f"{sample}.y4m"
    run(splot, "decode", samples / sample, "--output-format", "y4m", "--limit", frames, "-o", source)
    with source.open("rb") as file:
        header = len(file.readline())
    return (source.stat().st_size - header) // frames - len("FRAME\n")


def check_case(splot, avmdec, work, sizes, sample, frames, flags):
    with tempfile.TemporaryDirectory(dir=work) as case:
        stream, ours, avm = (pathlib.Path(case, name) for name in ("stream", "splot.yuv", "avm.yuv"))
        start = time.monotonic()
        run(splot, "encode", work / f"{sample}.y4m", "-o", stream, "--limit", frames, "--threads", 1,
            "--frame-hash", "frame", *flags.split())
        encoded = time.monotonic() - start
        run(splot, "validate", "--strict", stream)
        run(avmdec, "--verify=fatal", "--rawvideo", "-o", avm, stream)
        verified = run(splot, "decode", "--verify", "--threads", 1, "--output-format", "raw", "-o", ours, stream)
        if verified != f"verified the hashes of {frames} of {frames} output frames\n":
            raise RuntimeError(f"`splot decode --verify` did not verify each frame: {verified}")
        size, expected = avm.stat().st_size, frames * sizes[sample]
        if size != expected:
            raise RuntimeError(f"AVM wrote {size} bytes, expected {expected} for {frames} frames")
        if not filecmp.cmp(avm, ours, shallow=False):
            raise RuntimeError("the output of `splot decode` differs from AVM")
        return f"{stream.stat().st_size} bytes, encode {encoded:.1f} s, total {time.monotonic() - start:.1f} s"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("samples", type=pathlib.Path, help="directory for the EwoutH samples; absent ones are fetched")
    parser.add_argument("--splot", type=pathlib.Path, default=pathlib.Path("target/release/splot"))
    parser.add_argument("--avmdec", type=pathlib.Path, required=True)
    args = parser.parse_args()
    splot, avmdec = args.splot.resolve(), args.avmdec.resolve()
    names = sorted({sample for sample, _, _ in CASES})
    args.samples.mkdir(parents=True, exist_ok=True)
    subprocess.run([sys.executable, pathlib.Path(__file__).with_name("check-external-vectors.py"), "ewouth-av2",
                    args.samples, *(part for name in names for part in ("--fetch", name))], check=True)

    failed = 0
    with tempfile.TemporaryDirectory() as temp, \
            concurrent.futures.ThreadPoolExecutor(max_workers=os.cpu_count()) as pool:
        work = pathlib.Path(temp)
        sizes = dict(zip(names, pool.map(lambda name: decode_source(splot, args.samples, work, name), names)))
        jobs = {pool.submit(check_case, splot, avmdec, work, sizes, *case): case for case in CASES}
        for job in concurrent.futures.as_completed(jobs):
            sample, frames, flags = jobs[job]
            try:
                print(f"ok: {sample}, {frames} frames, {flags}: {job.result()}", flush=True)
            except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
                failed += 1
                print(f"FAILED: {sample}, {frames} frames, {flags}: {error}", flush=True)
    if failed:
        raise SystemExit(f"{failed} of {len(CASES)} encoder streams failed the AVM check.")
    print(f"AVM verified all {len(CASES)} encoder streams.")


if __name__ == "__main__":
    main()
