# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Encode natural and screen clips with the CLI and check them with AVM (CONF-AVM-DIFF-HARNESS).

The sources are decoded EwoutH samples, so the check needs no other downloads. Each
stream carries the hash of every encoder reconstruction. AVM must accept the stream,
confirm every hash, and write the same samples as `splot decode`.
"""

import argparse
import concurrent.futures
import filecmp
import hashlib
import shutil
import os
import pathlib
import subprocess
import sys
import tempfile
import time

SKY = "BlueSky_360p25_v2_qp110_130f.ivf"
PEOPLE = "FourPeople_480x270_60_qp110_130f.ivf"
VERTICAL = "Vertical_Bayshore_270x480_2997_qp110_130f.ivf"
DRIVING = "Netflix_DrivingPOV_720p_60fps_10bit_420_qp160_209f.ivf"
HD_10BIT = "RitualDance_1920x1080_60fps_10bit_420_qp160_120f.ivf"
SCREEN = "SceneComposition_1_screen_qp135_130f.ivf"

# (sample, frames, `splot encode` flags), longest encode first. Presets 0 to 2 are too slow for CI.
CASES = [
    (SKY, 49, "--preset 6 --rc cbr --bitrate 500"),
    (DRIVING, 33, "--preset 8 --rc vbr --bitrate 2500"),
    (DRIVING, 33, "--preset 10 --rc vbr --bitrate 2500"),
    (DRIVING, 33, "--preset 8 --rc cbr --bitrate 2500"),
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
        run(splot, "decode", "--threads", 1, "--output-format", "raw", "-o", ours, stream)
        size, expected = avm.stat().st_size, frames * sizes[sample]
        if size != expected:
            raise RuntimeError(f"AVM wrote {size} bytes, expected {expected} for {frames} frames")
        if not filecmp.cmp(avm, ours, shallow=False):
            raise RuntimeError("the output of `splot decode` differs from AVM")
        return f"{stream.stat().st_size} bytes, encode {encoded:.1f} s, total {time.monotonic() - start:.1f} s"


def ffmpeg_tool(work):
    """Use a checksum-pinned FFmpeg executable in the benchmark directory only."""
    import tarfile
    import urllib.request
    tool = work / "ffmpeg"
    bundle = "ffmpeg-n8.1.4-49-gaa9f7a5289-linux64-lgpl-8.1"
    url = ("https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/"
           "autobuild-2026-12-27-12-42/" + bundle + ".tar.xz")
    archive = work / (bundle + ".tar.xz")
    with urllib.request.urlopen(url, timeout=90) as r, archive.open("wb") as f:
        shutil.copyfileobj(r, f)
    if digest(archive) != "e20bc4f94aee6605ae0a3e510cb4616f60fe47b4732a36655d9a500b7278ae9c":
        raise RuntimeError("FFmpeg release hash mismatch")
    with tarfile.open(archive, "r:xz") as tar:
        member, = [m for m in tar if m.name.endswith("/bin/ffmpeg")]
        if not member.isfile():
            raise RuntimeError("unexpected FFmpeg archive")
        with tar.extractfile(member) as f, tool.open("wb") as out:
            shutil.copyfileobj(f, out)
    tool.chmod(0o700)
    version = subprocess.check_output([tool, "-version"], text=True).splitlines()
    print("RCtool", version[0], "libvmaf", any("enable-libvmaf" in l for l in version))
    return tool


def scale(ffmpeg, source, dest, n, w, h, pix):
    subprocess.run([ffmpeg, "-v", "error", "-threads", "1", "-filter_threads", "1",
                    "-f", "yuv4mpegpipe", "-i", source, "-vf",
                    f"trim=start_frame=0,setpts=PTS-STARTPTS,scale={w}:{h}:flags=lanczos,setsar=1",
                    "-fps_mode", "passthrough", "-pix_fmt", pix, "-strict", "-1",
                    "-frames:v", str(n), "-y", dest], check=True)
    print("RCsource", dest.name, digest(dest))


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def exact(splot, avmdec, samples, work):
    ffmpeg = ffmpeg_tool(work)
    original = work / "camera.y4m"
    src = work / "lanczos.y4m"
    run(splot, "decode", samples / DRIVING, "--output-format", "y4m", "--limit", 66, "--threads", 2, "-o", original)
    scale(ffmpeg, original, src, 65, 640, 360, "yuv420p10le")
    assert digest(src) == "3cf686259f0edd089fd0c7d7d35ae82dbca2d1d180cd07f1e49d67c9c22d2fd2"
    for hashes in (False, True):
        stream = work / f"report-{hashes}.ivf"
        ours = stream.with_suffix(".raw")
        oracle = stream.with_suffix(".avm")
        flags = ["--frame-hash", "frame"] if hashes else []
        run(splot, "encode", "--threads", 1, "--keyint", 120, "--preset", 6, "--limit", 49,
            "--bitrate", 692, "--stats", "--rc", "cbr", *flags, "-o", stream, src)
        run(splot, "validate", "--strict", stream)
        verify = ["--verify=fatal"] if hashes else []
        run(avmdec, *verify, "--rawvideo", "-o", oracle, stream)
        run(splot, "decode", "--output-format", "raw", "--threads", 1, "-o", ours, stream)
        assert oracle.stat().st_size == 49*640*360*3
        assert filecmp.cmp(oracle, ours, shallow=False)
        print("RCavm", hashes, stream.stat().st_size, digest(stream), digest(ours), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("samples", type=pathlib.Path, help="directory for the EwoutH samples; absent ones are fetched")
    parser.add_argument("--splot", type=pathlib.Path, default=pathlib.Path("target/release/splot"))
    parser.add_argument("--avmdec", type=pathlib.Path, required=True)
    args = parser.parse_args()
    splot, avmdec = args.splot.resolve(), args.avmdec.resolve()
    names = sorted({sample for sample, _, _ in CASES})
    args.samples.mkdir(parents=True, exist_ok=True)
    for name in names:
        subprocess.run([sys.executable, pathlib.Path(__file__).with_name("check-external-vectors.py"),
                        "ewouth-av2", args.samples, "--fetch", name], check=True)

    failed = 0
    with tempfile.TemporaryDirectory() as temp, \
            concurrent.futures.ThreadPoolExecutor(max_workers=os.cpu_count()) as pool:
        work = pathlib.Path(temp)
        exact(splot, avmdec, args.samples, work)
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
