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


def stream_prefix(src, n):
    with src.open("rb") as f:
        h = f.readline(512)
        parts = h.split()
        w = int(next(k[1:] for k in parts if k.startswith(b"W")))
        y = int(next(k[1:] for k in parts if k.startswith(b"H")))
        size = w*y*3 // (1 if b"p10" in h else 2)
        assert b"C420" in h or not any(k.startswith(b"C") for k in parts)
        for _ in range(n):
            assert f.readline(512).startswith(b"FRAME")
            assert len(f.read(size)) == size
        end = f.tell()
        f.seek(0)
        return f.read(end)


def encode(cmd, env, pipe=None):
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        start = time.monotonic()
        stdin = subprocess.PIPE if pipe is not None else None
        with subprocess.Popen(cmd, stdin=stdin, stdout=stdout, stderr=stderr, env=env) as p:
            if pipe is not None:
                try:
                    p.stdin.write(pipe)
                    p.stdin.close()
                except BrokenPipeError:
                    pass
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
    live = mode.startswith("live")
    length = [] if live else ["--limit", str(n)]
    cmd = [exe, "encode", *common, "--preset", str(preset), *length, *rate,
           "--stats", "--progress", "off", *flags, "-o", path, "-" if live else source]
    stdout, stderr, wall, usage = encode(cmd, env, stream_prefix(source, n) if live else None)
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


def limits():
    modes["delay"] = ("cbr", ["--low-delay", "--keyint", "32"], 1000, 500)


def replay(manifest):
    # Recheck the changed encoder only. Rebuild the comparison for any changed
    # payload, and measure both sides for the default IPPP configuration.
    expected = {}
    for c, m, p, n, t, digest_value in manifest:
        expected[c, m, p, n, t] = digest_value
    missing = {c for c, *_ in expected if c not in sources}
    if missing:
        print("RCmissing_replay", sorted(missing), flush=True)
    jobs = []
    for i, job in enumerate(expected):
        if job[0] in missing:
            continue
        labels = (("base", "head") if i % 2 == 0 else ("head", "base")) if job[2] == 10 else ("head",)
        jobs.extend([(*job, label) for label in labels])
    actual = run(jobs)
    changed = {}
    common = set()
    for entry in actual:
        d = entry[0]
        if d[5] == "head":
            index = tuple(d[:5])
            if d[14] == expected[index]:
                common.add(index)
            else:
                changed[index] = entry
                print("RCchanged", *index, d[14], flush=True)
    actual.extend(run([(*job, "base") for job in changed if job[2] != 10]))
    peers = [r for r in actual if tuple(r[0][:5]) in changed or r[0][2] == 10]
    frame_pairs(peers)
    qualities(peers)
    print("RCrelease_identity", len(expected), len(common), len(changed), len(missing), flush=True)
    return len(missing)


def base_only():
    # Keep the lookahead while coding every frame in display order. Check
    # both the CLI's estimate and actual unknown-duration stdin, with no limit.
    flags = ["--low-delay", "--preset-set", "lookahead_frames=4", "--content", "natural", "--keyint", "120"]
    modes["ip4"] = ("cbr", flags, 1000, 500)
    modes["liveip4"] = ("cbr", flags, 1000, 500)
    modes["live"] = ("cbr", ["--keyint", "120"], 1000, 500)
    modes["ipref"] = ("crf", flags, 1000, 500)
    # A finite high-to-low activity test and an abrupt cut in each direction.
    src = sources["change"]
    dest = out / "calm.y4m"
    with src.open("rb") as f, dest.open("wb") as w:
        w.write(f.readline())
        pictures = [f.read(6 + 192*128*3//2) for _ in range(49)]
        for index in [19, 18, 17, 16] + list(range(12)) + list(range(16, 49)):
            assert pictures[index].startswith(b"FRAME\n")
            w.write(pictures[index])
    sources["calm"] = dest
    rows = sample_grid(["aerial", "bees"], (33,), ["base", "head"], preset=6,
                       mode="ip4", label="ipref", quality=False)
    probes = [(c, mode, 6, n, 260, v)
              for c, n in (("calm", 16), ("change", 49), ("cuts", 49))
              for mode in ("liveip4", "ip4", "live") for v in ("base", "head")]
    stream = run(probes)
    frame_pairs(stream)
    qualities(rows + stream)
    compare_threads("aerial", 49, 360, 10, "cbr")
    print("RCbase_only", len(rows), len(stream), flush=True)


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
for c, file in (("drive", drive), ("roller", roller)):
    if c == "roller":
        fetch([roller])
    sources[c] = out / (c + "-200.y4m")
    decode(file, sources[c], 200)
    print("RCinputs", c, digest(sources[c]), flush=True)
# Repeat just one 8-bit and one 10-bit hierarchical point.
panel = {
    "aerial": "Aerial3200_1920x1080_5994_10bit_420_qp135_551f.ivf",
    "bees": "Vertical_bees_2997_1080x1920_qp135_150f.ivf",
    "dinner": "DinnerSceneCropped_1920x1080_2997fps_10bit_420_qp135_130f.ivf",
    "food": "FoodMarket_1920x1080_60fps_10bit_420_qp135_600f.ivf",
    "moto": "Motorcycle_1920x1080_30fps_8bit_qp135_130f.ivf",
    "trees": "TreesAndGrass_1920_1080_30fps_8bit_qp135_130f.ivf"
}
compressed(panel, ("trees",))

generated()
limits()
modes["multi"] = ("cbr", ["--keyint", "32"], 1000, 500)
# Each row contains the five fields identifying an encode and the SHA-256
# digest of its complete IVF from the preceding immutable release study.
cases = [
    ["drive","cbr",10,33,2500,"f803cd0e021a2d22d144e031d721267adc71a02045abe6ad7337d4dfe4a8c7c2"],
    ["roller","cbr",10,33,2500,"b45ef59b653c8ae941130d7795a4398cc462ae8dd19bec47ca9da109dcaa95d2"],
    ["dinner","cbr",6,33,22,"8a173cf3e44c864eca73fa3954b3bde587c59559cca7dfe01f9b2341863b3492"],
    ["dinner","cbr",6,33,12,"2314b5a53619ec4a7c4e2be9ef683f02016a5230e600a8a87d97f5dc017d2e05"],
    ["dinner","cbr",6,49,18,"fe9baf59964cad7e7598e6bec36bd1d681bd6ff55ca6e030ee3e4d14685d4bd3"],
    ["dinner","cbr",6,49,11,"eefa47341d3fc4d83aa60389616ccccf3839ba4fd49a6f6ff5b41094d1f420d3"],
    ["food","cbr",6,49,258,"0aec11aaa8e18e631450701097c968edab2957b655d05e7b84f0310a05d45610"],
    ["moto","cbr",6,49,620,"40355b3b0a79baf1b91ab72fa793317f09bb014b055d4242f42b9efca99acc8e"],
    ["trees","multi",6,129,50,"507d83ca22d514172fcc8237ec5f6b282e6147a25683f4369bfb04d191f97ac9"],
    ["aerial","cbr",10,7,360,"babf01b5ad928947a614d039d7807fc03e7d1a1f1cd8907915db7e25658a2b95"],
    ["aerial","cbr",10,8,360,"2f313965be6a121c3b60a7ca08b0831fff3bc5b30c7e297dc7f744a4eb1f59ff"],
    ["aerial","cbr",10,9,360,"044ef60acd1ed9e121d2dd7628319c869fcbe3663605ef817457b824324690ef"],
    ["aerial","cbr",10,17,360,"65aca60352b24c46a2aaab3c0681c9ee87617b98b6e78de8f2492bf1ca73c608"],
    ["aerial","cbr",10,24,360,"0879bb4c7c5285fa42c493e359568c71c8e5857b2e8f973b9ef4ec935e2c9d6d"],
    ["aerial","cbr",10,25,360,"164aa6a0414b53d1081e9a913ef2cdfc1b0b14b5cb972719c0a6d4353a5d1d86"],
    ["aerial","cbr",10,31,360,"56bfb98beee2b8ddf862d3e3cf7ca11813e884156af3bc1155cfe725cdf55839"],
    ["aerial","cbr",10,32,360,"ac1609ee10206ae7d982c4129a9e5b087c3ff1259d8fa0709e3cdcc37ffcf376"],
    ["aerial","cbr",10,33,360,"0ea605bdde984cea3d70755cd7b67455f8a7e3139655fe93ff3986c043ca827f"],
    ["aerial","delay",6,49,400,"cc8c8e823056e394012222aac7d0ae70b7a51b2374e386e7c35d310150971e4a"],
    ["bees","delay",6,49,240,"0de666aba3a9300cf6272129d96386daa89032e166997fc2f2f6f2f85b5f3fdc"],
    ["aerial","cbr",10,33,1013,"8d397b1242fb0b577a9843a753a5163b754ced0cdaeafc4d0fc4ec10d9a867eb"],
    ["aerial","cbr",10,33,587,"da3e41eb840bc9e507f7058bff3930ed68183df1b2e4f65fac9debf1b66e5109"],
    ["aerial","cbr",10,33,317,"d7871483f699d1b459ec412d78f4a7a176734ddb8401781c6fd396201cedc19b"],
    ["aerial","cbr",10,33,153,"da96999ee236fe80253aa05ac90828e4acceefdbdff12ca3034442320bae5a5b"],
    ["aerial","cbr",10,33,75,"fbd3196e5390c615eb8d6d871adb00789304507c45352d20afa2368daceb6147"],
    ["bees","cbr",10,33,650,"19872d3180316131683b1379a2462681f449dff2539f0ef2db3aad0257efe513"],
    ["bees","cbr",10,33,355,"dcd2eb74ae2521f2db2c436b91d9b2baba8a35615a481bec44c25f44b817b15b"],
    ["bees","cbr",10,33,182,"9b481b4071cf5236921d5bc251fcea46fbbc4459e066420182ffdbe028c8bb0b"],
    ["bees","cbr",10,33,89,"3220c7ea1fbfca824a18411b924f7f67de417c641dcd17068b4d03e5afff995d"],
    ["bees","cbr",10,33,44,"0997c2d73585e71147d0f3c4948b0f56872f4ebd64c6b0568ae63b98623818ca"],
]
absent = stage("identity", lambda: replay(cases))
stage("base-only", base_only)

if failed or absent:
    raise RuntimeError(f"unverified inputs or stages: {absent} {failed}")
print("RCcomplete", "identity and base-only cases", flush=True)

frozen_fast("8dd7a8445ce7173e782857167f5e487898e17b81", "d0640fc067e27965e7e8c8bb11c3f85a47bf1b82")
