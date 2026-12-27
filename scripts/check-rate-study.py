#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Development-only comparisons of window allocation, on the same release builds."""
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
import tempfile
import time

base, head, inputs, work = map(Path, sys.argv[1:])
drive = "Netflix_DrivingPOV_720p_60fps_10bit_420_qp160_209f.ivf"
roller = "Netflix_RollerCoaster_720p_60fps_10bit_420_qp135_599f.ivf"
people = "FourPeople_480x270_60_qp110_130f.ivf"
sky = "BlueSky_360p25_v2_qp110_130f.ivf"
shore = "Vertical_Bayshore_270x480_2997_qp110_130f.ivf"
samples = {"people": people, "sky": sky, "shore": shore}
sources = {name: work / Path(path).with_suffix(".y4m") for name, path in samples.items()}
bins = {"base": base, "head": head}
out = work / "allocation"
out.mkdir(exist_ok=True)
modes = {}
tracing = set()


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def decode(sample, dest, n, cli=base):
    subprocess.run([cli, "decode", inputs / sample, "--limit", str(n), "--threads", "2",
                    "--output-format", "y4m", "-o", dest], check=True, capture_output=True)


def fetch(names):
    subprocess.run([sys.executable, "scripts/check-external-vectors.py", "ewouth-av2",
                    inputs, *(arg for name in names for arg in ("--fetch", name))], check=True)


def planes(rows):
    return [round(-10 * math.log10(max(1.e-30, sum(10 ** (-float(r[key]) / 10)
            for r in rows) / len(rows))), 6) for key in ("psnr_y", "psnr_u", "psnr_v")]


def padding(packet):
    pos = pad = 0
    while pos < len(packet):
        start = pos
        size = shift = 0
        while True:
            byte = packet[pos]
            pos += 1
            size |= (byte & 127) << shift
            if byte < 128:
                break
            shift += 7
        assert size and pos + size <= len(packet)
        if ((packet[pos] >> 2) & 31) == 25:
            pad += pos + size - start
        pos += size
    return 8 * pad


def encode(cmd, env):
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        start = time.monotonic()
        with subprocess.Popen(cmd, stdout=stdout, stderr=stderr, env=env) as p:
            _, status, usage = os.wait4(p.pid, 0)
            p.returncode = os.waitstatus_to_exitcode(status)
        wall = time.monotonic() - start
        stdout.seek(0)
        stderr.seek(0)
        msg = stderr.read().decode()
        if p.returncode:
            raise RuntimeError(f"{cmd} {msg[-500:]}")
        return stdout.read().decode(), msg, wall, usage


def measure(job):
    clip, mode, preset, n, target, variant = job
    source = sources[clip]
    key = "-".join(map(str, job))
    path = out / (key + ".ivf")
    with source.open("rb") as f:
        header = f.readline().decode().split()
    num, den = map(int, next(k for k in header if k.startswith("F"))[1:].split(":"))
    env = os.environ.copy()
    if variant not in bins:
        env["SPLOT_RC_TRIAL"] = variant
    trace = job in tracing
    if trace:
        env["SPLOT_RC_TRACE"] = "1"
    exe = bins.get(variant, head)
    special = mode in modes
    rc, flags, buffer, initial = modes.get(mode, (mode, [], 1000, 500))
    common = [] if clip in ("drive", "roller") else ["--keyint", "120"]
    if special:
        common = []
    if "--threads" not in flags and (clip not in ("drive", "roller") or n != 200):
        common += ["--threads", "1"]
    rate = ["--bitrate", str(target), "--rc", rc] if rc in ("vbr", "cbr") else ["--" + rc, str(target)]
    cmd = [exe, "encode", *common, "--preset", str(preset), "--limit", str(n), *rate,
           "--stats", "--progress", "off", *flags, "-o", path, source]
    stdout, stderr, wall, usage = encode(cmd, env)
    rows = sorted(csv.DictReader(io.StringIO(stdout)), key=lambda r: int(r["pts"]))
    assert len(rows) == n, (key, len(rows), n)
    packets = []
    pad = 0
    with path.open("rb") as f:
        assert f.read(32)[:4] == b"DKIF"
        while h := f.read(12):
            size, pts = struct.unpack("<IQ", h)
            packet = f.read(size)
            assert len(packet) == size
            pad += padding(packet)
            packets.append((pts, 8 * size))
    budget = target * 1000 * den // num
    level = target * initial
    low = level
    late = overflow = 0
    for _, size in packets:
        low = min(low, level - size)
        late += int(level < size)
        level = max(0, level - size) + budget
        overflow += max(0, level - target * buffer)
        level = min(level, target * buffer)
    bits = sum(b for _, b in packets)
    y, u, v = planes(rows)
    groups = []
    for lo, hi in [(0, 1), (1, 17), (17, 33), (33, 65), (65, n)]:
        group = rows[lo:hi]
        if group:
            groups.append([int(group[0]["qp"]), sum(int(r["bits"]) for r in group), planes(group)[0]])
    ys = [round(float(r["psnr_y"]), 3) for r in rows]
    cpu = round(usage.ru_utime + usage.ru_stime, 5)
    extra = dict(cpu=cpu, rss=usage.ru_maxrss, pad=pad, late=late, spill=overflow,
                 timing=all(i == p for i, (p, _) in enumerate(packets)), last=ys[-1])
    data = [*job, bits, round((bits-pad)*num/(n*den*1000), 5), y, (6*y+u+v)/8,
            low, level, groups, round(wall, 2), digest(path), len(packets), extra]
    log = ["RCdata " + json.dumps(data, separators=(",", ":"))]
    if trace:
        log.append("RCpackets " + key + " " + json.dumps(packets, separators=(",", ":")))
        log.extend("RCtrace " + key + " " + line for line in stderr.splitlines() if line.startswith("RC"))
    return data, "\n".join(log), ys, packets


def run(jobs):
    jobs = list(jobs)
    assert len(jobs) == len(set(jobs)), "duplicate point"
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(4, os.cpu_count() or 1)) as pool:
        results = []
        for data, report, ys, packets in pool.map(measure, jobs):
            print(report, flush=True)
            results.append((data, ys, packets))
        return results


def ffmpeg_tool():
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


def scale(source, dest, n, w, h, pix):
    subprocess.run([ffmpeg, "-v", "error", "-threads", "1", "-filter_threads", "1",
                    "-f", "yuv4mpegpipe", "-i", source, "-vf",
                    f"trim=start_frame=0,setpts=PTS-STARTPTS,scale={w}:{h}:flags=lanczos,setsar=1",
                    "-fps_mode", "passthrough", "-pix_fmt", pix, "-strict", "-1",
                    "-frames:v", str(n), "-y", dest], check=True)
    print("RCsource", dest.name, digest(dest))


def prepare_drive():
    decode(drive, camera, 66)
    scale(camera, small, 65, 640, 360, "yuv420p10le")
    sources["lanczos"] = small
    print("RCinput", digest(small) == "3cf686259f0edd089fd0c7d7d35ae82dbca2d1d180cd07f1e49d67c9c22d2fd2")


def reference(rev, label):
    with tempfile.TemporaryDirectory(dir=out) as folder:
        src = Path(folder)
        with subprocess.Popen(["git", "archive", "--format=tar", rev], stdout=subprocess.PIPE) as archive:
            subprocess.run(["tar", "-xf", "-", "-C", src], stdin=archive.stdout, check=True)
        if archive.returncode:
            raise RuntimeError("git archive failed")
        target = src / "target"
        subprocess.run(["cargo", "build", "--release", "-p", "splot-cli", "--locked",
                        "--target-dir", target], cwd=src, check=True)
        dest = out / ("splot-" + rev[:9])
        shutil.copy2(target / "release" / "splot", dest)
        bins[label] = dest
        print("RCbinary", label, rev, digest(dest), flush=True)


print("Rate study: downloading checksum-pinned FFmpeg 8.1 and building the two reference CLIs", flush=True)
ffmpeg = ffmpeg_tool()
small = work / "lanczos.y4m"
camera = work / "driving-66.y4m"
prepare_drive()
sources["drive"] = work / "drive-200.y4m"
decode(drive, sources["drive"], 200)
point = ("lanczos", "cbr", 6, 49, 692)
tracing.update([(*point, "head"), (*point, "stock"), ("drive", "vbr", 8, 33, 2500, "head")])
results = run([(*point, v) for v in ("base", "stock", "head", "fixed", "free", "credit", "horizon",
                "last", "smooth", "strong", "project", "pressure", "gain", "repay", "half",
                "soft", "mix", "balance")])
assert results[0][0][14] == results[1][0][14]
print("RCmatch", results[0][0][14] == "f04f79dd12f94dd03326354e06b6bd31e1125918aaa156592011bb5e6f60e68e")
run([("drive", "vbr", p, 33, 2500, v) for p in (8, 10)
     for v in ("base", "head", "key20", "key26", "key28", "key32", "debt16")])
run([("drive", "cbr", 8, 33, 2500, v) for v in ("base", "head", "instant")])
for v in ("base", "head"):
    run([("drive", "vbr", 8, 200, 2500, v)])

# Four previously viewed titles. None are counted toward the held-out result.
dev = {"d": "lanczos", "p": "people", "s": "sky", "v": "shore"}
for key, clip in dev.items():
    sources[key] = work / ("dev-" + key + ".y4m")
    dim = (144, 256) if key == "v" else (256, 144)
    scale(sources[clip], sources[key], 49, *dim, "yuv420p10le" if key == "d" else "yuv420p")
cases = [(k, "crf", 6, n, q, "base") for k in dev for n in (33, 49) for q in (22, 30, 38, 46)]
cal = run(cases)
variants = ["base", "head", "smooth", "project", "mix", "repay", "pressure", "balance", "early", "soft"]
jobs = list(dict.fromkeys((d[0], "cbr", 6, d[3], max(1, round(d[7])), v)
                          for d, _, _ in cal for v in variants))
run(jobs)

# Build both historical release CLIs from the exact references in the issue.
reference("4338aa219a3909be0ed5272034ac7ea96c3726a5", "pre")
reference("13d6848926168aaf681b355159fc0f5e2ea1a555", "post")
prior = work / "prior-drive-200.y4m"
subprocess.run([bins["post"], "decode", inputs / drive, "--limit", "200", "--output-format", "y4m",
                "-o", prior], check=True, capture_output=True)
print("RCinputs", digest(sources["drive"]), digest(prior))
sources["drive"] = prior
for v in ("pre", "post"):
    run([("drive", "vbr", 8, 200, 2500, v)])
run([("drive", "vbr", 8, 33, t, v) for t in (1000, 2500, 5000, 10000)
     for v in ("pre", "post", "base", "head", "key28", "debt16") if t != 2500 or v in ("pre", "post")])
