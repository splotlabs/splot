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
    exe = bins[variant]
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
        ivf = f.read(32)
        assert ivf[:4] == b"DKIF" and len(ivf) == 32
        rate_num, rate_den = struct.unpack_from("<II", ivf, 16)
        assert rate_num > 0 and rate_den > 0 and rate_num*den == rate_den*num, key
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
    extra.update(cbu=u, crv=v)
    if "xpsnr_y" in rows[0]:
        noise = [10 ** (-float(r["xpsnr_y"])/20) for r in rows if not math.isnan(float(r["xpsnr_y"]))]
        if noise:
            extra["x"] = min(300., -20*math.log10(max(1.e-30, sum(noise)/len(noise))))
    extra["avgstep"] = round(sum(abs(int(a["qp"])-int(b["qp"])) for a,b in zip(rows,rows[1:])) / max(1,n-1), 3)
    extra["maxstep"] = max((abs(int(a["qp"])-int(b["qp"])) for a,b in zip(rows,rows[1:])), default=0)
    if variant in ("rec0", "rec1"):
        extra["recode"] = stderr.count("RCrecode")
    if n > 32:
        extra["f32"] = [int(rows[32]["qp"]), int(rows[32]["bits"]), ys[32]]
    if n > 64:
        extra["f64"] = [int(rows[64]["qp"]), int(rows[64]["bits"]), ys[64]]
    if rc == "cbr":
        extra["fps"] = [rate_num, rate_den]
        assert extra["timing"] and (not pad or "--cbr-padding" in flags), key
        extra["limits"] = [buffer, initial]
        capacity = target * buffer * rate_num
        level_n = minimum_n = target * initial * rate_num
        missed = 0
        for pts, size in packets:
            level_n -= size * rate_num
            minimum_n = min(minimum_n, level_n)
            missed += int(level_n < 0)
            level_n = min(capacity, max(0, level_n) + target*1000*rate_den)
        extra.update(rational_low=minimum_n//rate_num, rational_late=missed)
        assert minimum_n >= low * rate_num, key
    if rc == "crf" and "--max-bitrate" not in flags:
        t = max(1, round((bits-pad)*num/(n*den*1000)))
        extra["target"] = t
        reserve = buffer_result(packets, t, (num, den), buffer, initial)[0]
        extra["reserve"] = reserve
        extra["witness"] = reserve >= 0 and abs((bits-pad)*num/(n*den*1000*t)-1) <= 0.05 and extra["timing"]
    data = [*job, bits, round((bits-pad)*num/(n*den*1000), 5), y, (6*y+u+v)/8,
            low, level, groups, round(wall, 2), digest(path), len(packets), extra]
    log = ["RCdata " + json.dumps(data, separators=(",", ":"))]
    if trace or rc == "cbr" and variant in ("base", "head"):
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
    assert digest(small) == "3cf686259f0edd089fd0c7d7d35ae82dbca2d1d180cd07f1e49d67c9c22d2fd2"
    print("RCinput", True, flush=True)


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
        key = (d[0], mode, preset, d[3], d[-1]["target"])
        if mode in ("cbr", "multi", "vbr") and d[4] == 34:
            tracing.update((*key, v) for v in order)
        jobs.extend((*key, v) for v in order)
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
        # Keep the detail metrics already calculated by the VMAF model. Report
        # only scalar summaries of external footage. A score of -1 indicates
        # that the model did not expose a submetric.
        def component(name):
            values = []
            for frame in scores["frames"]:
                row = frame["metrics"]
                value = row.get("integer_" + name, row.get(name))
                if value is not None and math.isfinite(value):
                    values.append(value)
            return sum(values) / len(values) if values else -1
        jumps = [abs(a-b) for a,b in zip(vmaf,vmaf[1:])]
        return (sum(vmaf)/n, -10 * math.log10(max(1.e-12, 1-sum(ssim)/n)), min(vmaf),
                component("adm2"), component("vif_scale0"), sum(jumps)/len(jumps), max(jumps))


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


wide_titles = ["truck","johnny","crowd","food","toddler","cosmos","moto","boxing","square"]


def wide_source(k, src, fmt):
    if k in wide_titles:
        key = "wide_" + k
        dst = out / (key + ".y4m")
        scale(src, dst, 49, 640, 360, fmt)
        sources[key] = dst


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
            wide_source(key, original, pix)


def raw_sample(key, name, ten=False):
    import urllib.request
    url = "https://media.xiph.org/video/derf/" + name
    n = 49
    max_bytes = (4096 * 2160 * 3 if ten else 352 * 288 * 3 // 2) * n + 65536
    with tempfile.TemporaryDirectory(dir=out) as folder:
        src = Path(folder) / "raw.y4m"
        range_file = Path(folder) / "download"
        cursor = retries = 0
        with range_file.open("wb") as temp:
            while cursor < max_bytes and retries <= 3:
                end = min(max_bytes, cursor + (64 << 20))
                request = urllib.request.Request(url, headers={"Range": f"bytes={cursor}-{end-1}"})
                try:
                    with urllib.request.urlopen(request, timeout=100) as response:
                        if response.status == 206:
                            if not response.headers.get("Content-Range", "").startswith(f"bytes {cursor}-"):
                                raise ValueError(f"unexpected byte range at {cursor}")
                        elif cursor != 0:
                            raise ValueError("range resumption unavailable")
                        else:
                            end = max_bytes
                        while cursor < end:
                            data = response.read(min(end-cursor, 1 << 20))
                            if not data:
                                raise OSError("range truncated")
                            cursor += temp.write(data)
                except (OSError, http.client.HTTPException):
                    retries += 1
        with range_file.open("rb") as r, src.open("wb") as file:
            header = r.readline(512)
            assert b"YUV4MPEG2 " in header and ((b"p10" in header) == ten), header[:68]
            w, h = (4096, 2160) if ten else (352, 288)
            assert f"W{w} H{h}".encode() in header
            file.write(header)
            size = w*h*3 if ten else w*h*3//2
            lower = 0
            for _ in range(n):
                marker = r.readline(512)
                assert marker.startswith(b"FRAME"), marker[:44]
                frame = r.read(size)
                assert len(frame) == size
                if ten:
                    lower += sum(1 for x in frame[:w*h*2:2048] if x & 3)
                file.write(marker)
                file.write(frame)
        print("RCraw", key, header.decode().strip(), digest(src), "nonshifted", lower, flush=True)
        if ten:
            assert lower > 0, "10-bit samples are aligned to 8 bits"
        dest = out / (key + ".y4m")
        scale(src, dest, n, 320 if ten else 192, 180 if ten else 144,
              "yuv420p10le" if ten else "yuv420p")
        sources[key] = dest
        wide_source(key, src, "yuv420p10le" if ten else "yuv420p")


def detail_chart():
    # Build a native ten-bit texture with small text, a pan and a moving foreground.
    from array import array
    glyphs = ((17,17,17,17,17,10,4), (30,17,17,30,17,17,30), (30,17,17,30,20,18,17),
              (0,0,0,0,0,0,0), (4,12,4,4,4,4,14), (14,17,19,21,25,17,14))
    w, h = 256, 144
    dest = out / "texture.y4m"
    with dest.open("wb") as file:
        file.write(f"YUV4MPEG2 W{w} H{h} F60:1 Ip A1:1 C420p10\n".encode())
        for i in range(49):
            plane = array("H")
            for y in range(h):
                for x in range(w):
                    u = (x+i) % w
                    v = 420 + u//3 + y//5 + int(120*math.sin((y+3*u)/19.0))
                    v += int(84*math.sin(u*0.4+y*y/96.)) + (u*15331 ^ y*2903 ^ u*y*1177) % 115
                    if 25 <= y < 51:
                        v = 170 + (2*u+y)//5
                        gx, gy = u-72, y-28
                        for j, k in ((gx, gy), (gx//2, (gy-9)//2)):
                            if 0 <= j < 36 and 0 <= k < 7 and glyphs[j//6][k] & (16 >> (j%6)):
                                v = 820 if gy < 9 else 655
                    elif 51 <= y < 68:
                        v = 410 + 61*((u+2*y)%5) + (y*u*1027 % 80)
                    if i >= 13 and 0 <= x-5*(i-13) < 20 and y > 55:
                        v = 148 + (i*317 ^ x*691 ^ y*1317) % 248
                    plane.append(v)
            plane.extend(array("H", [512])*(w*h//2))
            file.write(b"FRAME\n" + plane.tobytes())
    sources["texture"] = dest
    modes["detail"] = ("cbr", ["--content", "natural", "--keyint", "120"], 1000, 500)
    modes["textref"] = ("vbr", ["--content", "natural", "--keyint", "120"], 1000, 500)
    panel = run([("texture", m, p, 49, 275, v)
                 for m, p in (("detail", 6), ("textref", 8)) for v in ("base","head")])
    frame_pairs(panel)
    qualities(panel)
    for a, b in (panel[:2], panel[2:]):
        if a[0][14] == b[0][14]:
            print("RCsamechart", a[0][2], flush=True)
            continue
        import base64
        paths = [dest]
        for data, _, _ in (a, b):
            assert data[0] == "texture"
            path = out / ("-".join(map(str, data[:6])) + ".ivf")
            dec = path.with_suffix(".y4m")
            subprocess.run([base, "decode", path, "--threads", "1", "--output-format", "y4m", "-o", dec],
                           capture_output=True, check=True)
            paths.append(dec)
        samples = []
        for path in paths:
            with path.open("rb") as f:
                header = f.readline()
                assert b"W256 H144" in header and b"p10" in header
                frames = []
                for i in range(49):
                    assert f.readline().startswith(b"FRAME")
                    luma = array("H")
                    luma.frombytes(f.read(2*w*h))
                    f.read(w*h)
                    frames.append(bytes(x//4 for x in luma))
                samples.append(frames)
        patch = out / "detail.gray"
        with patch.open("wb") as f:
            for i in (0, 1, 16, 17, 32, 48):
                for y in range(22, 79):
                    x = 68-i
                    for frames in samples:
                        f.write(frames[i][y*w+x:y*w+x+88])
        png = subprocess.check_output([ffmpeg, "-v", "error", "-f", "rawvideo", "-s", "264x342",
            "-pixel_format", "gray", "-i", patch, "-frames:v", "1", "-vf", "scale=528:684:flags=neighbor",
            "-c:v", "png", "-compression_level", "9", "-f", "image2pipe", "-"])
        encoded = base64.b64encode(png).decode()
        for i in range(0, len(encoded), 2048):
            print("RCcrop texture", a[0][2], encoded[i:i+2048], flush=True)


def comparison_build(rev, label):
    with tempfile.TemporaryDirectory(dir=out) as folder:
        src = Path(folder)
        with subprocess.Popen(["git", "archive", "--format=tar", rev], stdout=subprocess.PIPE) as archive:
            subprocess.run(["tar", "-xf", "-", "-C", src], stdin=archive.stdout, check=True)
        if archive.returncode:
            raise RuntimeError("git archive failed")
        if label in ("rec0", "rec1"):
            path = src / "crates/splot-encode/src/encoder.rs"
            text = path.read_text()
            guard = "        while let Some(next) = room.and_then(|room| coarser(&tries, room, self.config.bit_depth)) {"
            assert text.count(guard) == 1
            path.write_text(text.replace(guard, guard + '\n            eprintln!("RCrecode");'))
        target = src / "target"
        subprocess.run(["cargo", "build", "--release", "-p", "splot-cli", "--locked",
                        "--target-dir", target], cwd=src, check=True)
        dest = out / ("splot-" + label)
        shutil.copy2(target / "release" / "splot", dest)
        bins[label] = dest
        print("RCbinary", label, rev, digest(dest), flush=True)


def history(primary):
    comparison_build("4338aa219a3909be0ed5272034ac7ea96c3726a5", "prior")
    comparison_build("37aa6461708a4011e01c8039b1cfac80994b138a", "r3126")
    jobs = [(*d[:5], label) for d, _, _ in primary if d[5] == "base"
            for label in ("prior", "r3126")]
    results = run(jobs)
    print("RChistory", len(results), flush=True)
    tested = {d[5]: d for d, _, _ in results if d[0] == "lanczos" and d[4] == 692}
    assert tested["r3126"][14] == "f04f79dd12f94dd03326354e06b6bd31e1125918aaa156592011bb5e6f60e68e"
    print("RCissue3129", *(tested[k][6:9] for k in ("prior", "r3126")), flush=True)


def retry_measurements(primary, long, fast):
    # The release encoder carries no profiling flags. Check byte parity with a copy
    # that counts entries into the existing frame-size retry loop.
    for ref, label in (("HEAD^1", "rec0"), ("HEAD", "rec1")):
        rev = subprocess.check_output(["git", "rev-parse", ref], text=True).strip()
        comparison_build(rev, label)
    jobs = {}
    for d, _, _ in primary + long + fast:
        if d[3] < 49 or tuple(d[:6]) not in tracing:
            continue
        key = (*d[:5], "rec0" if d[5] == "base" else "rec1")
        jobs[key] = d[14]
    assert jobs
    for d, _, _ in run(jobs):
        assert jobs[tuple(d[:6])] == d[14], d[:6]
    print("RCcounter_matches", len(jobs), flush=True)


def next_key(clips):
    modes["keys"] = ("vbr", ["--keyint", "32", "--no-scene-cut"], 1000, 500)
    cases = [(k, "keys", p, 49, t, v) for k in clips if k in sources
             for p in (8, 10) for t in (200, 400, 800) for v in ("base", "head")]
    results = run(cases)
    frame_pairs(results)
    return results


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


def stage(name, function):
    import traceback
    print("RCstart", name, flush=True)
    try:
        result = function()
        print("RCdone", name, flush=True)
        return result
    except Exception:
        traceback.print_exc()
        failed.append(name)
        return []


failed = []


def chart():
    # Original small glyphs, thin diagonal edges, repeated textures and a sharp change in motion.
    glyphs = ((15,16,16,14,1,1,30), (30,17,17,30,16,16,16), (16,16,16,16,16,16,31),
              (14,17,17,17,17,17,14), (31,4,4,4,4,4,4), (0,0,0,0,0,0,0),
              (4,12,4,4,4,4,14), (14,17,1,2,4,8,31), (30,1,1,14,1,1,30))
    w, h = 192, 128
    dst = out / "type.y4m"
    with dst.open("wb") as file:
        file.write(f"YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg\n".encode())
        for i in range(49):
            shift = 0 if i < 8 else i-8
            plane = bytearray()
            for y in range(h):
                for x in range(w):
                    u = (x + shift) % w
                    v = 50 + ((u // 8) * (y // 8) * 63 % 129)
                    if y < 46:
                        v = 20 + (x+y)//8
                        for scale, top in [(1, 6), (2, 22)]:
                            gx, gy = (u-12)//scale, (y-top)//scale
                            if 0 <= gy < 7 and 0 <= gx < 54:
                                if glyphs[gx//6][gy] & (32 >> (gx%6)):
                                    v = 232
                    elif y < 75:
                        v = 92 + ((3*u + y//3) % 8) * 11 + (((u*y*14599) >> 3) & 31)
                    elif min((u+y)%43, (2*u-y)%37) == 1:
                        v = 222
                    plane.append(v)
            file.write(b"FRAME\n" + plane + bytes([128])*(w*h//2))
    sources["type"] = dst


def controls():
    modes["cap"] = ("crf", ["--max-bitrate", "200", "--keyint", "32"], 1000, 500)
    modes["screen"] = ("cbr", ["--content", "screen", "--keyint", "32"], 1000, 500)
    modes["twopass"] = ("vbr", ["--two-pass"], 1000, 500)
    jobs = []
    for c, n, p, m, t in [
            ("aerial", 33, 6, "crf", 32), ("aerial", 17, 8, "qp", 140),
            ("aerial", 33, 6, "cap", 29), ("aerial", 33, 8, "twopass", 300),
            ("ocean", 9, 8, "lossless", 1), ("ocean", 49, 8, "vbr", 300),
            ("type", 49, 6, "screen", 120), ("dota", 49, 8, "screen", 250)]:
        jobs.extend((c, m, p, n, t, v) for v in ("base", "head"))
    streams = run(jobs)
    for (x, _, _), (y, _, _) in zip(streams[::2], streams[1::2]):
        print("RCprotected", *x[:5], x[14] == y[14], flush=True)


def stress():
    modes["delay"] = ("cbr", ["--low-delay", "--keyint", "32"], 1000, 500)
    for b, i in [(250, 125), (500, 100), (1000, 800), (2000, 1000)]:
        modes[f"buffer{b}"] = ("cbr", ["--buffer", str(b), "--initial-buffer", str(i),
                                      "--keyint", "32"], b, i)
    modes["padded"] = ("cbr", ["--cbr-padding", "--buffer", "400", "--initial-buffer", "200",
                              "--keyint", "32"], 400, 200)
    modes["plain"] = ("cbr", ["--buffer", "400", "--initial-buffer", "200", "--keyint", "32"], 400, 200)
    jobs = [(c, m, 6, 49, t, v) for c, t in [("aerial", 400), ("bees", 240), ("change", 260)]
            for m in ("delay", "buffer250", "buffer500", "buffer1000", "buffer2000", "plain", "padded")
            for v in ("base", "head")]
    jobs += [("static", m, 6, 49, 300, v) for m in ("padded", "plain") for v in ("base", "head")]
    jobs += [("type", "cbr", 6, 49, t, v) for t in (100, 240) for v in ("base", "head")]
    results = run(jobs)
    frame_pairs(results)
    compare_threads("aerial", 49, 360, 8, "vbr")
    compare_threads("bees", 49, 240, 6, "cbr")
    return results


def speeds():
    sources["a"] = out / "small10.y4m"
    sources["b"] = out / "small8.y4m"
    scale(sources["aerial"], sources["a"], 33, 96, 64, "yuv420p10le")
    scale(sources["bees"], sources["b"], 33, 64, 96, "yuv420p")
    for p in (8, 10, 3):
        sample_grid(("aerial", "bees"), (33,), ["base", "head"], preset=p, quality=False)
    results = run([(k, "cbr", 0, 33, t, v) for k, t in (("a", 160), ("b", 100)) for v in ("base", "head")])
    frame_pairs(results)


def profile():
    for trial in range(4):
        order = ["base", "head"] if trial in (0, 3) else ["head", "base"]
        label = f"wall{trial}"
        modes[label] = ("cbr", ["--keyint", "120"], 1000, 500)
        for v in order:
            run([("lanczos", label, 6, 49, 692, v)])


def cbr_reproduction():
    # Keep launch order balanced for CPU comparisons inside the same release run.
    trials = []
    for i, t in enumerate((346, 489, 692, 979, 1384)):
        order = ["base", "head"] if i % 2 == 0 else ["head", "base"]
        trials.extend(("lanczos", "cbr", 6, 49, t, v) for v in order)
    results = run(trials)
    current = next(d for d, _, _ in results if d[4:6] == [692, "base"])
    # Upstream now enables perceptual AQ. Check the original hash on #3126 in history().
    print("RCcurrent", current[14], current[6:9], flush=True)
    frame_pairs(results)
    qualities(results)
    return results


def tiny_windows():
    # Include the ambiguous boundary at exactly one full window and a very short tail.
    rows = run([("aerial", m, p, n, 360, v) for m in ("cbr", "vbr") for p in (6, 8, 10)
                for n in (7, 8, 9, 17, 24, 25, 31, 32, 33) for v in ("base", "head")])
    for (a, _, _), (b, _, _) in zip(rows[::2], rows[1::2]):
        print("RCboundary", *a[:5], a[14] == b[14], a[7], b[7])




def issue_vbr():
    expected = {
        "drive": "319e25e0e9455bd39d9cb4b4aa7ab3cb410f750382b18e2abcbe1a6f4f43f025",
        "roller": "28675a8c8629fe808cfb1e6d94a9897edfa9513e16dc16db79f0e13aadd7080b",
    }
    fetch([roller])
    rows = []
    for c, name in (("drive", drive), ("roller", roller)):
        sources[c] = out / (c + "-200.y4m")
        decode(name, sources[c], 200)
        digest_in = digest(sources[c])
        print("RCinputs", c, digest_in, flush=True)
        assert expected[c] == digest_in, c
        points = []
        for p in (8, 10):
            for t in (1000, 2500, 5000, 10000):
                points.append((c, "vbr", p, 33, t))
                if p == 8:
                    points.append((c, "vbr", p, 65, t))
            points.append((c, "cbr", p, 33, 2500))
        points.append((c, "vbr", 6, 33, 2500))
        jobs = [(*point, v) for i, point in enumerate(points)
                for v in (("base", "head") if i % 2 == 0 else ("head", "base"))]
        rows.extend(run(jobs))
        for p in (8, 10):
            rates = (1000, 2500, 5000, 10000) if p == 8 else (2500,)
            for i, t in enumerate(rates):
                for v in (("base", "head") if i % 2 == 0 else ("head", "base")):
                    rows.extend(run([(c, "vbr", p, 200, t, v)]))
    frame_pairs(rows)
    qualities([x for x in rows if x[0][4] == 2500])
    return rows


def frozen_fast(sha, base_rev):
    """Run the repository's fast checks in a clean checkout of the actual candidate."""
    import tomllib
    with tempfile.TemporaryDirectory() as tmp:
        clone = Path(tmp) / "frozen"
        tools = Path(tmp) / "tools"
        subprocess.run(["git", "clone", "--local", "--quiet", "--no-checkout", ".", clone], check=True)
        subprocess.run(["git", "checkout", "--quiet", "--detach", sha], cwd=clone, check=True)
        original = subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], cwd=clone, text=True)
        print("RCfrozen", sha, original.strip(), base_rev, flush=True)
        assert not (clone / "scripts/check-rate-study.py").exists()
        for file in ("encoder", "rate_control", "rate_control_tests", "trace_tests",
                     "config", "config/options", "cli_driver", "gop"):
            path = Path("crates/splot-encode/src") / (file + ".rs")
            assert digest(path) == digest(clone / path), file
        channel = tomllib.loads((clone / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        environment = os.environ.copy()
        environment["SPLOT_LOC_BASE"] = base_rev
        environment["RUSTUP_TOOLCHAIN"] = channel
        environment["PATH"] = str(tools / "bin") + os.pathsep + environment["PATH"]
        subprocess.run(["rustup", "component", "add", "rustfmt", "clippy", "--toolchain", channel],
                       cwd=clone, env=environment, check=True)
        subprocess.run(["cargo", "install", "dupehound@0.1.2", "--locked", "--root", tools],
                       cwd=clone, env=environment, check=True)
        subprocess.run(["cargo", "xtask", "ci", "--fast"], cwd=clone, env=environment, check=True)
        print("RCfast", sha, "passed", flush=True)


print("Evaluating the frozen encoder. Report any unavailable source separately.", flush=True)
ffmpeg = ffmpeg_tool()
small = work / "lanczos.y4m"
camera = work / "driving-66.y4m"
prepare_drive()
tracing.update(("lanczos", "cbr", 6, 49, 692, v) for v in ("base", "head"))
reproduction = stage("issue-3129", cbr_reproduction)
stage("isolated-cpu", profile)
stage("issue-3139", issue_vbr)

main_panel = {
    "concert": "Artistic_Concert_1920x1080_25fps_qp135_130f.ivf",
    "cosmos": "CosmosCaterpillar_2048x858p24_hdr10_hdr10_qp135_130f.ivf",
    "dinner": "DinnerSceneCropped_1920x1080_2997fps_10bit_420_qp135_130f.ivf",
    "truck": "EuroTruckSimulator2_1920x1080p60_qp135_130f.ivf",
    "food": "FoodMarket_1920x1080_60fps_10bit_420_qp135_600f.ivf",
    "johnny": "Johnny_1280x720_60_qp135_600f.ivf",
    "life": "Life_1080p30_qp135_130f.ivf",
    "moto": "Motorcycle_1920x1080_30fps_8bit_qp135_130f.ivf",
    "crayon": "Noise_AnimationCrayon_1920x1080_2398fps_qp135_130f.ivf",
    "sniper": "Sniper_1920x1080P_30fps_8bit_qp135_130f.ivf",
    "toddler": "ToddlerFountain_1920x1080_2997fps_10bit_420_qp135_130f.ivf",
    "tunnel": "TunnelFlag_1920x1080_60fps_10bit_420_qp135_600f.ivf",
    "cup": "WorldCup_1920x1080_30p_qp135_151f.ivf",
    "burn": "controlled_burn_720p_420_qp135_334f.ivf",
    "crowd": "crowd_run_1080p50_qp135_500f.ivf",
    "pedestrian": "pedestrian_area_1080p25_qp135_375f.ivf",
    "river": "riverbed_1080p25_qp135_250f.ivf",
    "wind": "west_wind_easy_720p_420_qp135_570f.ivf"
}
longer = ["concert","truck","food","johnny","moto","crayon","toddler","tunnel","cup","crowd"]
extended = {"johnny":577,"wind":529,"crowd":449,"food":577}
counts = {k:129 for k in longer}
counts.update(extended)
omitted = []
for k, path in main_panel.items():
    try:
        compressed({k:path}, counts)
    except (OSError, subprocess.SubprocessError) as err:
        omitted.append(k)
        print("RCmissing", k, str(err)[:144], flush=True)

import http.client
for k, name in [
        ("bus", "y4m/bus_cif.y4m"), ("foreman", "y4m/foreman_cif.y4m"), ("football", "y4m/football_cif.y4m"),
        ("boxing", "ElFuente/Netflix_BoxingPractice_4096x2160_60fps_10bit_420.y4m"),
        ("square", "ElFuente/Netflix_SquareAndTimelapse_4096x2160_60fps_10bit_420.y4m")]:
    try:
        raw_sample(k, name, k in ("boxing", "square"))
    except (OSError, ValueError, AssertionError, subprocess.SubprocessError, http.client.HTTPException) as err:
        omitted.append(k)
        print("RCmissing", k, str(err)[:160], flush=True)
# Retry transient failures once after the other downloads have finished.
for k in omitted.copy():
    if k not in main_panel:
        continue
    try:
        compressed({k:main_panel[k]}, counts)
    except (OSError, subprocess.SubprocessError) as err:
        print("RCunavailable", k, str(err)[:144], flush=True)
    else:
        omitted.remove(k)
        print("RCrecovered", k, flush=True)
print("RCpanel", sorted(omitted), flush=True)

titles = [c for c in [*main_panel, "bus", "foreman", "football", "boxing", "square"] if c in sources]
pair = ["base", "head"]
short = sample_grid(titles, (33, 49), pair, quality=False)
modes["multi"] = ("cbr", ["--keyint", "32"], 1000, 500)
modes["longref"] = ("crf", ["--keyint", "32"], 1000, 500)
long = sample_grid([k for k in longer if k in sources], (129,), pair, mode="multi", label="longref", quality=False)
far = []
for k, n in extended.items():
    if k in sources:
        far.extend(sample_grid([k], (n,), pair, qs=(26, 34, 42), quality=False))

depth = [k for k in ["cosmos","food","toddler","tunnel","dinner","boxing","square"] if k in sources]
fast = []
for p in (8, 10):
    fast.extend(sample_grid(depth, (49,), pair, preset=p, mode="vbr", quality=False))
second_keys = next_key(depth)
wide = sample_grid(["wide_" + k for k in wide_titles if "wide_" + k in sources], (49,), pair, quality=False)
print("RCtotals", *(len(g) for g in [short, long, far, wide, fast, second_keys]), flush=True)
qualities(short + long + fast + far + wide + second_keys)
print("RCcomplete", "frozen comparison", flush=True)
detail_chart()
history(short + fast + wide + reproduction)
retry_measurements(short, long, fast)

# Regression checks on development inputs and the prior buffer fault.
panel = {
    "aerial": "Aerial3200_1920x1080_5994_10bit_420_qp135_551f.ivf",
    "bees": "Vertical_bees_2997_1080x1920_qp135_150f.ivf",
    "dota": "DOTA2_1920x1080_60_8bit_420_qp110_130f.ivf",
    "ocean": "Noise_Ocean_1920x1080_60fps_filmgrain_qp135_130f.ivf",
    "trees": "TreesAndGrass_1920_1080_30fps_8bit_qp135_130f.ivf"
}
compressed(panel, ("trees",))
run([("trees", "multi", 6, 129, 50, v) for v in pair])
generated()
chart()
stage("controls", controls)
stage("window-boundary", tiny_windows)
stress_rows = stage("buffers-threads-chart", stress)
stage("preset-grid", speeds)
if failed:
    raise RuntimeError(f"failed study steps: {failed}")
print("RCcomplete", "regressions", flush=True)

frozen_fast("8e0b4ebd3d41f09f711a610723bb168e610dc73d", "fb0f2c3c9bb95d8135cd74b0fcc8c1bb3b0116b1")
