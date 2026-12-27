#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Development-only comparisons of window allocation using the release builds."""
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
study_dir = tempfile.TemporaryDirectory(prefix="allocation-", dir=work.parent)
work = Path(study_dir.name)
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
    trace = job in tracing
    exe = base if variant == "base" else head
    if variant != "base":
        env["SPLOT_RC_TRIAL"] = variant
        if trace:
            env["SPLOT_RC_TRACE"] = "1"
    special = mode in modes
    rc, flags, buffer, initial = modes.get(mode, (mode, [], 1000, 500))
    common = [] if clip in ("drive", "roller") else ["--keyint", "120"]
    if special:
        common = []
    if "--threads" not in flags and (clip not in ("drive", "roller") or n != 200):
        common += ["--threads", "1"]
    rate = ["--bitrate", str(target), "--rc", rc] if rc in ("vbr", "cbr") else ["--" + rc, str(target)]
    if rc == "lossless":
        rate = ["--lossless"]
    cmd = [exe, "encode", *common, "--preset", str(preset), "--limit", str(n), *rate,
           "--stats", "--progress", "off", *flags, "-o", path, source]
    stdout, stderr, wall, usage = encode(cmd, env)
    rows = sorted(csv.DictReader(io.StringIO(stdout)), key=lambda r: int(r["pts"]))
    coded = len(rows)
    if coded < n:
        # Splot omits a stats row for a show-existing repeat of an identical input.
        keyed = {int(r["pts"]): r for r in rows}
        rows = []
        for i in range(n):
            if i in keyed:
                rows.append(keyed[i])
            else:
                assert i > 0
                rows.append(dict(rows[-1], bits=0))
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
    if "--max-bitrate" in flags:
        limit_rate = int(flags[flags.index("--max-bitrate") + 1])
    else:
        limit_rate = target
    low, level, late, overflow, drift, burst = buffer_result(packets, limit_rate, (num, den), buffer, initial)
    bits = sum(b for _, b in packets)
    y, u, v = planes(rows)
    groups = []
    for lo, hi in [(0, 1), (1, 17), (17, 33), (33, 65), (65, n)]:
        group = rows[lo:hi]
        if group:
            groups.append([int(group[0]["qp"]), sum(int(r["bits"]) for r in group), planes(group)[0]])
    ys = [round(min(300., float(r["psnr_y"])), 3) for r in rows]
    cpu = round(usage.ru_utime + usage.ru_stime, 5)
    extra = dict(cpu=cpu, rss=usage.ru_maxrss, pad=pad, late=late, spill=overflow,
                 timing=(len(packets) == n and all(i == p for i, (p, _) in enumerate(packets))),
                 drift=drift, burst=burst, coded=coded, last=ys[-1])
    if "xpsnr_y" in rows[0]:
        extra["x"] = min(300., sum(float(r["xpsnr_y"]) for r in rows)/len(rows))
    if variant in ("rec0", "rec1"):
        extra["recode"] = stderr.count("RCrecode")
    if n > 32:
        extra["f32"] = [int(rows[32]["qp"]), int(rows[32]["bits"]), ys[32]]
    if n > 64:
        extra["f64"] = [int(rows[64]["qp"]), int(rows[64]["bits"]), ys[64]]
    if rc == "crf" and "--max-bitrate" not in flags:
        t = max(1, round((bits-pad)*num/(n*den*1000)))
        extra["target"] = t
        reserve = buffer_result(packets, t, (num, den), buffer, initial)[0]
        extra["witness"] = reserve >= 0 and abs((bits-pad)*num/(n*den*1000*t)-1) <= 0.05 and extra["timing"]
    data = [*job, bits, round((bits-pad)*num/(n*den*1000), 5), y, (6*y+u+v)/8,
            low, level, groups, round(wall, 2), digest(path), len(packets), extra]
    log = ["RCdata " + json.dumps(data, separators=(",", ":"))]
    if trace:
        log.append("RCpackets " + key + " " + json.dumps(packets, separators=(",", ":")))
        for line in stderr.splitlines():
            if line.startswith("RCframe") and line.split()[4] != "0":
                continue
            if line.startswith("RC"):
                log.append("RCtrace " + key + " " + line)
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


def rate_settings(clip):
    with sources[clip].open("rb") as f:
        header = f.readline().decode().strip()
    return tuple(map(int, next(k for k in header.split() if k.startswith("F"))[1:].split(":")))


def buffer_result(packets, target, fps, buffer=1000, initial=500):
    num, den = fps
    budget = max(1, target * 1000 * den // num)
    level = low = target * initial
    late = overflow = 0
    worst = maximum = spent = 0
    for i, (pts, size) in enumerate(packets):
        assert pts == i, (pts, i)
        low = min(low, level - size)
        late += int(level < size)
        level = max(0, level - size) + budget
        overflow += max(0, level - target * buffer)
        level = min(level, target * buffer)
        spent += size
        worst = max(worst, abs(spent - budget*(i+1)))
    for i in range(0, len(packets), 16):
        group = packets[i:i+16]
        maximum = max(maximum, abs(sum(b for _, b in group)-budget*len(group)))
    return low, level, late, overflow, worst, maximum


def sample_grid(titles, lengths, variants, preset=6, qs=(22, 28, 34, 40, 46), mode="cbr",
                quality=True, label="crf"):
    cases = [(k, label, preset, n, q, "base") for k in titles for n in lengths for q in qs]
    captures = run(cases)
    jobs = []
    for i, (d, _, _) in enumerate(captures):
        order = variants if i % 2 == 0 else variants[::-1]
        jobs.extend((d[0], mode, preset, d[3], d[-1]["target"], v) for v in order)
    results = run(list(dict.fromkeys(jobs)))
    frame_pairs(results)
    if quality:
        qualities([x for x in results if x[0][5] in ("base", "head")])
    return results


def compare_threads(clip, n, rate, preset, mode):
    jobs = []
    for nt in (1, 2, 8):
        name = f"thread{nt}{mode}"
        modes[name] = (mode, ["--threads", str(nt), "--keyint", "32"], 1000, 500)
        jobs.append((clip, name, preset, n, rate, "head"))
    hashes = [d[14] for d, _, _ in run(jobs)]
    assert len(set(hashes)) == 1, (clip, hashes)
    print("RCthreads", clip, n, rate, preset, mode, hashes[0], flush=True)


def metrics(entry):
    import re
    data, ys, packets = entry
    clip, mode, preset, n, target, variant = data[:6]
    key = "-".join(map(str, data[:6]))
    path = out / (key + ".ivf")
    with tempfile.TemporaryDirectory(dir=out) as folder:
        folder = Path(folder)
        dec = folder.resolve() / "test.y4m"
        subprocess.run([base, "decode", path, "--threads", "1", "--output-format", "y4m", "-o", dec],
                       capture_output=True, check=True)
        filters = (f"[0:v]trim=end_frame={n},settb=1/25,setpts=N,split=2[a][b];"
                   f"[1:v]trim=end_frame={n},settb=1/25,setpts=N,split=2[c][d];"
                   "[a][c]libvmaf=n_threads=1:log_fmt=json:log_path=scores.json[v];"
                   "[b][d]ssim=stats_file=ssim.txt[s]")
        cmd = [ffmpeg.resolve(), "-nostdin", "-v", "error", "-filter_complex_threads", "1", "-threads", "1",
               "-i", dec, "-threads", "1", "-i", sources[clip].resolve(),
               "-filter_complex", filters, "-map", "[v]", "-map", "[s]", "-f", "null", "-"]
        subprocess.run(cmd, check=True, cwd=folder)
        scores = json.loads((folder / "scores.json").read_text())
        ssim = [float(t) for t in re.findall(r"All:([0-9.]+)", (folder / "ssim.txt").read_text())]
        vmaf = [f["metrics"]["vmaf"] for f in scores["frames"]]
        assert len(ssim) == n == len(vmaf), (key, len(vmaf), len(ssim), n)
        return sum(vmaf)/n, -10 * math.log10(max(1.e-12, 1-sum(ssim)/n)), min(vmaf)


def qualities(entries):
    unique = {}
    for entry in entries:
        data = entry[0]
        unique.setdefault((data[0], data[14]), entry)
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(4, os.cpu_count() or 1)) as pool:
        scores = dict(zip(unique, pool.map(metrics, unique.values())))
    for data, _, _ in entries:
        metrics_row = scores[data[0], data[14]]
        print("RCmetric", *data[:6], *[round(x, 6) for x in metrics_row], flush=True)


def frame_pairs(results):
    from statistics import pstdev
    pairs = {}
    for data, ys, packets in results:
        pairs.setdefault(tuple(data[:5]), {})[data[5]] = (ys, packets)
    for key, rows in pairs.items():
        if "base" not in rows or "head" not in rows:
            continue
        a, b = rows["base"][0], rows["head"][0]
        if not all(math.isfinite(x) for x in a+b):
            continue
        q = [y-x for x,y in zip(a,b)]
        def movement(ys):
            return sum(abs(x-y) for x,y in zip(ys,ys[1:]))/(len(ys)-1)
        worst_jump = max(abs(j-i) - abs(y-x) for x,y,i,j in zip(a,a[1:],b,b[1:]))
        vals = [pstdev(a), pstdev(b), movement(a), movement(b), min(q), q.index(min(q)),
                min(a), min(b), worst_jump]
        print("RCquality", *key, *[round(t, 3) for t in vals], flush=True)


def compressed(panel, long_names):
    for key, sample in panel.items():
        n = long_names.get(key, 49) if isinstance(long_names, dict) else (129 if key in long_names else 49)
        fetch([sample])
        with tempfile.TemporaryDirectory(dir=out) as folder:
            original = Path(folder) / "source.y4m"
            decode(sample, original, n)
            with original.open("rb") as f:
                header = f.readline().decode().strip()
            pix = "yuv420p10le" if "p10" in header else "yuv420p"
            size = (144, 256) if key in ("bees", "carnaby") else (256, 144)
            dst = out / (key + ".y4m")
            scale(original, dst, n, *size, pix)
            sources[key] = dst
            print("RCclip", key, n, header, flush=True)


def generated():
    w, h = 192, 128
    for name in ("change", "static", "cuts"):
        dst = out / (name + ".y4m")
        with dst.open("wb") as f:
            f.write(f"YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg\n".encode())
            for i in range(129):
                shift = 0 if name == "static" else max(0, i-15)*3
                scene = i // 32 if name == "cuts" else 0
                offset = 357*scene + shift
                plane = bytearray()
                for y in range(h):
                    for x in range(w):
                        u, v = x + offset, y + 97*scene
                        tile = (((u//12)*5+(v//9)*3) % 7) * 17
                        k = (u*73471 + v*14599) ^ ((u//3)*v*3121)
                        if name == "change" and 16 <= i < 80:
                            k ^= i * ((u+1)*143 + v*1177)
                        plane.append(30 + tile + ((k >> 6) & 63))
                f.write(b"FRAME\n" + plane + bytes([128])*(w*h//2))
        sources[name] = dst


print("Checking requested rates and decoded quality with the release CLIs.", flush=True)
ffmpeg = ffmpeg_tool()
small = work / "lanczos.y4m"
camera = work / "driving-66.y4m"
prepare_drive()
for clip, name in samples.items():
    decode(name, sources[clip], 65)
sources["drive"] = work / "drive-33.y4m"
decode(drive, sources["drive"], 33)


dev = {"d": "lanczos", "p": "people", "s": "sky", "v": "shore"}
for key, clip in dev.items():
    sources[key] = work / ("dev-" + key + ".y4m")
    dim = (144, 256) if key == "v" else (256, 144)
    scale(sources[clip], sources[key], 49, *dim, "yuv420p10le" if key == "d" else "yuv420p")




panel = {
    "aerial": "Aerial3200_1920x1080_5994_10bit_420_qp135_551f.ivf",
    "bees": "Vertical_bees_2997_1080x1920_qp135_150f.ivf",
    "dota": "DOTA2_1920x1080_60_8bit_420_qp110_130f.ivf",
    "ocean": "Noise_Ocean_1920x1080_60fps_filmgrain_qp135_130f.ivf"
}
compressed(panel, ())
generated()

points = [
    ["d","cbr",6,33,1005],
    ["d","cbr",6,33,454],
    ["d","cbr",6,33,203],
    ["d","cbr",6,33,89],
    ["d","cbr",6,49,955],
    ["d","cbr",6,49,403],
    ["d","cbr",6,49,169],
    ["d","cbr",6,49,71],
    ["p","cbr",6,33,521],
    ["p","cbr",6,33,300],
    ["p","cbr",6,33,157],
    ["p","cbr",6,33,73],
    ["p","cbr",6,49,443],
    ["p","cbr",6,49,237],
    ["p","cbr",6,49,118],
    ["p","cbr",6,49,55],
    ["s","cbr",6,33,520],
    ["s","cbr",6,33,191],
    ["s","cbr",6,33,64],
    ["s","cbr",6,33,27],
    ["s","cbr",6,49,503],
    ["s","cbr",6,49,183],
    ["s","cbr",6,49,58],
    ["s","cbr",6,49,25],
    ["v","cbr",6,33,443],
    ["v","cbr",6,33,172],
    ["v","cbr",6,33,45],
    ["v","cbr",6,33,13],
    ["v","cbr",6,49,435],
    ["v","cbr",6,49,163],
    ["v","cbr",6,49,39],
    ["v","cbr",6,49,12],
    ["aerial","cbr",6,33,765],
    ["aerial","cbr",6,33,429],
    ["aerial","cbr",6,33,244],
    ["aerial","cbr",6,33,140],
    ["aerial","cbr",6,33,72],
    ["aerial","cbr",6,49,689],
    ["aerial","cbr",6,49,357],
    ["aerial","cbr",6,49,196],
    ["aerial","cbr",6,49,103],
    ["aerial","cbr",6,49,53],
    ["bees","cbr",6,33,554],
    ["bees","cbr",6,33,291],
    ["bees","cbr",6,33,161],
    ["bees","cbr",6,33,86],
    ["bees","cbr",6,33,46],
    ["bees","cbr",6,49,510],
    ["bees","cbr",6,49,260],
    ["bees","cbr",6,49,136],
    ["bees","cbr",6,49,69],
    ["bees","cbr",6,49,35],
    ["dota","cbr",6,33,1135],
    ["dota","cbr",6,33,704],
    ["dota","cbr",6,33,405],
    ["dota","cbr",6,33,210],
    ["dota","cbr",6,33,96],
    ["dota","cbr",6,49,1101],
    ["dota","cbr",6,49,663],
    ["dota","cbr",6,49,366],
    ["dota","cbr",6,49,179],
    ["dota","cbr",6,49,81],
    ["ocean","cbr",6,33,100],
    ["ocean","cbr",6,33,52],
    ["ocean","cbr",6,33,30],
    ["ocean","cbr",6,33,19],
    ["ocean","cbr",6,33,13],
    ["ocean","cbr",6,49,96],
    ["ocean","cbr",6,49,47],
    ["ocean","cbr",6,49,28],
    ["ocean","cbr",6,49,17],
    ["ocean","cbr",6,49,11],
    ["change","cbr",6,33,1431],
    ["change","cbr",6,33,1041],
    ["change","cbr",6,33,623],
    ["change","cbr",6,33,173],
    ["change","cbr",6,33,55],
    ["change","cbr",6,49,1815],
    ["change","cbr",6,49,1295],
    ["change","cbr",6,49,767],
    ["change","cbr",6,49,179],
    ["change","cbr",6,49,42],
    ["cuts","cbr",6,33,237],
    ["cuts","cbr",6,33,194],
    ["cuts","cbr",6,33,147],
    ["cuts","cbr",6,33,92],
    ["cuts","cbr",6,33,48],
    ["cuts","cbr",6,49,199],
    ["cuts","cbr",6,49,169],
    ["cuts","cbr",6,49,132],
    ["cuts","cbr",6,49,91],
    ["cuts","cbr",6,49,51],
    ["aerial","cbr",8,33,849],
    ["aerial","cbr",8,33,472],
    ["aerial","cbr",8,33,269],
    ["aerial","cbr",8,33,144],
    ["aerial","cbr",8,33,70],
    ["bees","cbr",8,33,576],
    ["bees","cbr",8,33,303],
    ["bees","cbr",8,33,162],
    ["bees","cbr",8,33,83],
    ["bees","cbr",8,33,43],
    ["aerial","cbr",10,33,1010],
    ["aerial","cbr",10,33,583],
    ["aerial","cbr",10,33,313],
    ["aerial","cbr",10,33,157],
    ["aerial","cbr",10,33,75],
    ["bees","cbr",10,33,652],
    ["bees","cbr",10,33,353],
    ["bees","cbr",10,33,180],
    ["bees","cbr",10,33,90],
    ["bees","cbr",10,33,45]
]

modes["delay"] = ("cbr", ["--low-delay", "--keyint", "32"], 1000, 500)
for b, i in [(250, 125), (500, 100), (1000, 800), (2000, 1000)]:
    modes[f"buffer{b}"] = ("cbr", ["--buffer", str(b), "--initial-buffer", str(i),
                                  "--keyint", "32"], b, i)
jobs = {}
def test(point, variants, trace=()):
    for v in variants.split():
        job = (*point, v)
        jobs[job] = 1
        if v in trace:
            tracing.add(job)


for c, rate in [("aerial", 400), ("bees", 240), ("change", 260)]:
    test((c, "delay", 6, 49, rate), "base head", ("head",) if c=="aerial" else ())
    for b in (250, 500, 1000, 2000):
        more = " nodefer noshort limited" if c == "change" else ""
        test((c, f"buffer{b}", 6, 49, rate), "base head" + more,
             ("stock", "head", "nodefer", "noshort") if b == 2000 else ())
for n in (7, 8, 9, 15, 17, 24, 25, 31, 32, 33):
    for p in (6, 8, 10):
        for rc in ("vbr", "cbr"):
            test(("aerial", rc, p, n, 360), "base head", ("head",) if n in (8, 31, 32) else ())
for t in (346, 489, 692, 979, 1384):
    test(("lanczos", "cbr", 6, 49, t),
         "base head open20 open28 open32 open36 extra both learn shrink soft",
         ("head", "open28", "open32", "both", "shrink") if t == 692 else ())

for c, rc, p, n, t in points:
    extra = ""
    if p == 6 and c in ("aerial", "d"):
        extra = " open20 open28 open32 open36 extra both learn shrink soft"
    elif p == 6 and c in ("change", "cuts"):
        extra = " nodefer noshort limited soft"
    elif p == 6:
        extra = " soft noshort"
    elif c == "aerial":
        extra = " k12 k16 k20 k28 k32 six eight ten twelve loan noshort"
    elif c == "bees":
        extra = " nodefer noshort"
    test((c, rc, p, n, t), "base head" + extra,
         ("head", "k16", "eight") if p > 6 or c in ("cuts","change") else ())

print("RCstart allocation", len(jobs), flush=True)
results = run(jobs)
frame_pairs([x for x in results if x[0][3] > 1])
print("RCdone allocation", len(jobs), flush=True)
fetch([roller])
sources["roller"] = work / "roller-33.y4m"
decode(roller, sources["roller"], 33)
jobs.clear()
for c in ("drive", "roller"):
    for p in (8, 10):
        for t in (1000, 2500, 5000, 10000):
            test((c, "vbr", p, 33, t), "head k16 k20 k28 k32 six eight ten",
                 ("head",) if t == 2500 else ())
        test((c, "cbr", p, 33, 2500), "base head k16 k20 eight ten", ("head",))
print("RCstart highdepth", len(jobs), flush=True)
run(jobs)
print("RCdone highdepth", len(jobs), flush=True)
