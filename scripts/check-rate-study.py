#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Draft comparison of the opening allocation and refinement proposals."""
import concurrent.futures
import csv
import hashlib
import io
import json
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import time

base, head, inputs, work = map(Path, sys.argv[1:])
drive = "Netflix_DrivingPOV_720p_60fps_10bit_420_qp160_209f.ivf"
people = "FourPeople_480x270_60_qp110_130f.ivf"
sky = "BlueSky_360p25_v2_qp110_130f.ivf"
camera = work / "driving-200.y4m"
small = work / "lanczos.y4m"
sources = {"drive": (camera, []), "half": (camera, ["--resize-denominator", "16"]),
           "people": (work / Path(people).with_suffix(".y4m"), []),
           "sky": (work / Path(sky).with_suffix(".y4m"), [])}


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def decode(source, dest, n):
    subprocess.run([base, "decode", inputs / source, "--limit", str(n), "--threads", "2",
                    "--output-format", "y4m", "-o", dest], check=True)


def planes(rows):
    return [round(-10 * math.log10(max(1.e-30, sum(10 ** (-float(r[key]) / 10)
            for r in rows) / len(rows))), 6) for key in ("psnr_y", "psnr_u", "psnr_v")]


def measure(job):
    clip, mode, preset, n, target, variant = job
    source, resize = sources[clip]
    key = "-".join(map(str, job))
    path = work / (key + ".ivf")
    with source.open("rb") as f:
        header = f.readline().decode().split()
    num, den = map(int, next(k for k in header if k.startswith("F"))[1:].split(":"))
    env = os.environ.copy()
    if variant not in ("base", "head"):
        env["SPLOT_RC_TRIAL"] = variant
    trace = variant in ("head", "stock") and (clip in ("lanczos", "half") or
                                               (clip == "drive" and preset == 8 and n == 33))
    if trace:
        env["SPLOT_RC_TRACE"] = "1"
    exe = base if variant == "base" else head
    flags = [] if clip == "drive" else ["--threads", "1", "--keyint", "120"]
    if clip == "drive" and n != 200:
        flags = ["--threads", "1"]
    cmd = [exe, "encode", *flags, "--preset", str(preset), "--limit", str(n),
           "--bitrate", str(target), "--stats", "--rc", mode, "--progress", "off",
           *resize, "-o", path, source]
    start = time.monotonic()
    proc = subprocess.run(cmd, capture_output=True, env=env, text=True)
    wall = time.monotonic() - start
    if proc.returncode:
        raise RuntimeError(f"{key} {proc.stderr[-500:]}")
    rows = sorted(csv.DictReader(io.StringIO(proc.stdout)), key=lambda r: int(r["pts"]))
    assert len(rows) == n, (len(rows), n)
    packets = []
    with path.open("rb") as f:
        assert f.read(32)[:4] == b"DKIF"
        while h := f.read(12):
            size, pts = struct.unpack("<IQ", h)
            assert len(f.read(size)) == size
            packets.append((pts, 8 * size))
    budget = target * 1000 * den // num
    level = target * 500
    low = level
    for _, size in packets:
        low = min(low, level - size)
        level = min(target * 1000, max(0, level - size) + budget)
    bits = sum(b for _, b in packets)
    y, u, v = planes(rows)
    groups = []
    for lo, hi in [(0, 1), (1, 17), (17, 33), (33, 65), (65, n)]:
        group = rows[lo:hi]
        if group:
            groups.append([int(group[0]["qp"]), sum(int(r["bits"]) for r in group), planes(group)[0]])
    data = [*job, bits, round(bits * num / (n * den * 1000), 5), y, (6*y+u+v)/8,
            low, level, groups, round(wall, 2), digest(path), len(packets)]
    log = ["RCdata " + json.dumps(data, separators=(",", ":"))]
    if trace:
        log.append("RCpackets " + key + " " + json.dumps(packets, separators=(",", ":")))
        log.extend("RCtrace " + key + " " + line for line in proc.stderr.splitlines() if line.startswith("RC"))
    return "\n".join(log)


def run(jobs):
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(4, os.cpu_count() or 1)) as pool:
        for report in pool.map(measure, jobs):
            print(report, flush=True)


decode(drive, camera, 200)
scaled = "half"
if shutil.which("ffmpeg"):
    subprocess.run(["ffmpeg", "-v", "error", "-threads", "1", "-filter_threads", "1",
                    "-f", "yuv4mpegpipe", "-i", camera, "-vf",
                    "trim=start_frame=0,setpts=PTS-STARTPTS,scale=640:360:flags=lanczos,setsar=1",
                    "-fps_mode", "passthrough", "-pix_fmt", "yuv420p10le", "-strict", "-1",
                    "-frames:v", "65", "-y", small], check=True)
    print("RCsource", digest(small))
    sources["lanczos"] = (small, [])
    scaled = "lanczos"
else:
    print("RCsource resize-denominator 16 (different from issue input)")

run([(scaled, "cbr", 6, 49, 692, trial) for trial in
     ["base", "stock", "head", "fixed", "free", "credit", "horizon", "smooth",
      "strong", "gentle", "project", "gain", "key", "mix"]])
run([("drive", "vbr", p, 33, 2500, trial) for p in (8, 10)
     for trial in ["base", "head", "stock", "short", "long", "forecast"]])
run([(clip, "cbr", 6, 33, 500, trial) for clip in ("people", "sky")
     for trial in ["base", "head", "fixed", "credit", "horizon", "project", "gain", "mix"]])
for binary in ("base", "head"):
    run([("drive", "vbr", 8, 200, 2500, binary)])
