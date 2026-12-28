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
    exe = bins.get(variant, study)
    if variant not in bins:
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
            if line.startswith("RCframe") and line.split()[4] != "0" and clip != "lanczos":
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



# Use a throwaway clone for instrumented and experimental code only.
trial_regions = [
    ("        self.spend(stats.bits, budget);\n", r'''        if std::env::var_os("SPLOT_RC_TRACE").is_some() {
            let prior = self.model_q8[usize::from(frame.is_screen)][class(&frame)];
            let planned = with_offset(self.base, frame.qindex_offset, frame.bit_depth);
            eprintln!("RCframe {} {} {:?} {} {} {} {} {} {} {} {} {} {} {:?}",
                stats.frame_index, frame.display_index, frame.frame_type, frame.layer,
                frame.complexity, frame.min_complexity, planned, stats.qp, budget,
                self.predict(&frame, planned), stats.bits, self.drift, self.excess, prior);
        }
        self.spend(stats.bits, budget);
'''),
    ("        let horizon = if ending {\n            frames\n        } else if start < self.debt_end {\n            frames.max(VBR_DEBT_FRAMES)\n        } else {\n            frames.max(self.horizon)\n        };\n        let drift = self.window_drift(window, ending);\n        let repaid = drift * i128::from(frames) / i128::from(horizon.max(1));\n        let budget = target\n            .saturating_sub(repaid as i64)\n            .clamp(target / 4, target.saturating_mul(2));\n        let (loan, key_limit) = self.opening_credit(window, frames, end);\n        let max = first.map_or(1, |info| max_qindex(info.bit_depth));\n        let inter = first.is_some_and(|f| f.frame_type == FrameType::Inter);\n        let buffer_high = self.horizon == 1 && self.drift < -self.drift_limits.0 / 2;\n        let min = if inter && !is_first && !buffer_high {\n            let credit = -self.drift.min(0);\n            let limit = if self.horizon == 1 && frames > 1 {\n                self.drift_limits.0.min(target)\n            } else {\n                self.drift_limits.0\n            };\n            let extra = credit.min(limit) * i64::from(INTER_QINDEX_DROP) / limit.max(1);\n            self.base\n                .saturating_sub(INTER_QINDEX_DROP + extra as u16)\n                .clamp(1, max)\n        } else {\n            1\n        };\n        self.base = first_fitting_qindex(min, max, |base| {\n            let debit = |left: u64, info: &FramePlanInfo| {\n                let qindex = with_offset(base, info.qindex_offset, info.bit_depth);\n                let bits = self.predict(info, qindex);\n                let left = if info.frame_index == 0 && bits <= key_limit {\n                    left.saturating_add(loan)\n                } else {\n                    left\n                };\n                left.checked_sub(bits)\n            };\n            window.iter().try_fold(budget as u64, debit).is_some()\n        });\n    }\n\n", r'''        let horizon = if ending {
            frames
        } else if start < self.debt_end {
            frames.max(VBR_DEBT_FRAMES)
        } else {
            frames.max(self.horizon)
        };
        let study = std::env::var("SPLOT_RC_TRIAL").unwrap_or_default();
        let trial = match study.as_str() {
            "before" | "alone" => "none",
            "head" | "" => "head",
            "prior" => "reserve",
            "lightkey" => "early",
            "plain" | "least" | "light" | "early4" | "early8" | "mix4" | "soft" | "push" | "both" | "refs" | "firm" | "layers" | "shape" | "direct" | "damp" | "response" | "strict" | "wide" | "shield" | "repay" | "borrow" => "limit",
            
            method => method,
        };
        let trace = std::env::var_os("SPLOT_RC_TRACE").is_some();
        let cbr = self.horizon == 1;
        let terminal = first.is_some_and(|f| end >= f.group_end);
        let old = matches!(trial, "" | "head" | "reserve");
        let conservative = matches!(trial, "limit" | "mixed" | "quiet" | "gather" | "select");
        let keep_open = conservative || matches!(trial, "tail" | "release" | "early" | "cold");
        let default_drift = if ending {
            i128::from(self.drift).min(i128::from(self.excess).max(0))
        } else {
            i128::from(self.drift)
        };
        let mut drift = if old || keep_open {
            self.window_drift(window, ending)
        } else {
            default_drift
        };
        if cbr && !ending && self.drift > 0 && self.excess > 0 && self.opening_complexity > 0
            && let Some(f) = first
            && f.frame_index == 1 && f.display_index >= self.debt_end && frames > VBR_HORIZON_FRAMES
            && f.group_end.saturating_sub(end) >= VBR_HORIZON_FRAMES as u64
            && window.iter().all(|f| f.frame_type == FrameType::Inter)
        {
            let debt = i128::from(self.drift.min(self.excess));
            let flat = window.iter().filter(|f| is_flat(f)).count() as u64;
            let work = window.iter().filter(|f| f.layer == 0).count() as u128 * u128::from(f.complexity);
            let remaining = i128::from(f.group_end.saturating_sub(1)).clamp(1, i128::from(frames) * 2);
            let charge = debt * i128::from(frames) / remaining;
            let bound = default_drift - debt + charge;
            match trial {
                "early" => drift = default_drift - debt / 4,
                "cold" => drift = bound,
                "mixed" if flat > 0 && flat < frames as u64 => drift = default_drift - debt / 4,
                "quiet" if flat > 0 => drift = bound,
                "select" if work < u128::from(self.opening_complexity) => {
                    drift = default_drift;
                }
                "gather" if work < u128::from(self.opening_complexity) => {
                    drift = default_drift - debt / 4;
                }
                _ => {}
            }
        }
        let repaid = drift * i128::from(frames) / i128::from(horizon.max(1));
        let budget = target
            .saturating_sub(repaid as i64)
            .clamp(target / 4, target.saturating_mul(2));
        let max = first.map_or(1, |info| max_qindex(info.bit_depth));
        let inter = first.is_some_and(|f| f.frame_type == FrameType::Inter);
        let buffer_high = self.horizon == 1 && self.drift < -self.drift_limits.0 / 2;
        let min = if inter && !is_first && !buffer_high {
            let credit = -self.drift.min(0);
            let limit = if old && self.horizon == 1 && frames > 1 {
                self.drift_limits.0.min(target)
            } else {
                self.drift_limits.0
            };
            let extra = credit.min(limit) * i64::from(INTER_QINDEX_DROP) / limit.max(1);
            self.base
                .saturating_sub(INTER_QINDEX_DROP + extra as u16)
                .clamp(1, max)
        } else {
            1
        };
        let prev_end = self.debt_end;
        let (mut loan, mut key_limit) = self.opening_credit(window, frames, end);
        let layered = window.iter().any(|f| f.layer > 0);
        let old_fit = first_fitting_qindex(1, max, |base| {
            window.iter().try_fold(budget as u64, |left, f| {
                let q = with_offset(base, f.qindex_offset, f.bit_depth);
                left.checked_sub(self.predict(f, q))
            }).is_some()
        });
        if loan > 0 && let Some(key) = first {
            let q = with_offset(old_fit, key.qindex_offset, key.bit_depth);
            let key_cost = self.predict(key, q);
            let flat = window.iter().skip(1).filter(|f| is_flat(f)).count();
            let enough = match trial {
                "basic" => key_cost < 2 * self.frame_bits || (!layered && key_cost.saturating_mul(2) > budget as u64),
                "sixth" => key_cost.saturating_mul(2) < 3 * self.frame_bits || (!layered && key_cost.saturating_mul(2) > budget as u64),
                "narrow" => key_cost < 2 * self.frame_bits || key_cost.saturating_mul(2) > budget as u64,
                "smoothrun" | "softkey" => {
                    let unit = self.frame_bits.max(1);
                    let low = key_cost.saturating_mul(2).saturating_sub(3 * unit).min(unit);
                    let high = if layered && trial == "smoothrun" {
                        unit
                    } else {
                        (5 * unit).saturating_sub(key_cost).min(unit)
                    };
                    let share = low.min(high);
                    loan = (u128::from(loan) * u128::from(share) / u128::from(unit)) as u64;
                    let cap = self.frame_bits * frames as u64;
                    key_limit = (cap + loan) / if layered { 2 } else { 4 };
                    loan == 0
                }
                "lighter" => {
                    if key_cost < 2 * self.frame_bits {
                        loan /= 2;
                        key_limit = (self.frame_bits * frames as u64 + loan) / if layered { 2 } else { 4 };
                    }
                    !layered && key_cost.saturating_mul(2) > budget as u64
                }
                "third" => key_cost.saturating_mul(3) > budget as u64,
                "two" => key_cost.saturating_mul(3) > 2 * budget as u64,
                "hold" => key_cost.saturating_mul(2) > budget as u64 || flat > 0,
                "ip" => !layered && key_cost.saturating_mul(2) > budget as u64,
                "limit" | "mixed" | "quiet" | "gather" | "select" => {
                    !layered && key_cost.saturating_mul(2) > budget as u64
                        || frames >= OPENING_FRAMES && (key_cost.saturating_mul(2) > budget as u64 || flat > 0)
                }
                "span" => key_cost.saturating_mul(2) > budget as u64,
                "twelve" => {
                    key_limit = self.frame_bits.saturating_mul(4);
                    false
                }
                "none" => true,
                _ => cbr && !old && !keep_open,
            };
            if trace {
                eprintln!("RCestimate {frames} {budget} {key_cost} {old_fit} {layered} {flat} {loan} {enough}");
            }
            if enough {
                loan = 0;
                self.debt_end = prev_end;
            }
        }
        let desired = if loan == 0 {
            old_fit
        } else {
            first_fitting_qindex(1, max, |base| {
                let debit = |left: u64, info: &FramePlanInfo| {
                    let qindex = with_offset(base, info.qindex_offset, info.bit_depth);
                    let bits = self.predict(info, qindex);
                    let left = if info.frame_index == 0 && bits <= key_limit {
                        left.saturating_add(loan)
                    } else {
                        left
                    };
                    left.checked_sub(bits)
                };
                window.iter().try_fold(budget as u64, debit).is_some()
            })
        };
        let mut release = 0;
        if cbr && inter && frames > 1 && min > desired
            && first.is_some_and(|f| f.frame_index > 1)
            && window.iter().all(|f| f.frame_type == FrameType::Inter)
        {
            let gap = min - desired;
            let cost = window.iter().fold(0u64, |s, f| {
                let q = with_offset(min, f.qindex_offset, f.bit_depth);
                s.saturating_add(self.predict(f, q))
            });
            let risk = cost.saturating_mul(100) / (budget as u64).max(1);
            release = match trial {
                "ease" | "release" | "select" => (gap / 4).min(10),
                "strong" => (gap / 2).min(12),
                "final" | "tail" if terminal => (gap / 4).min(10),
                "press" | "gather" if risk < 60 => (gap / 4).min(8),
                "fade" if self.drift > 0 => (gap / 3).min(8),
                _ => 0,
            };
            if trace {
                eprintln!("RCestimate gap {gap} {cost} {risk} {release}");
            }
        }
        if trace {
            eprintln!(
                "RCwindow {start} {frames} {ending} {target} {budget} {} {} {} {min} {desired} {release} {terminal}",
                self.base, self.drift, self.excess
            );
        }
        self.base = desired.max(min - release);
    }

'''),
    ("    reserve_key: bool,\n}\n\n", r'''    reserve_key: bool,
    left: Vec<FramePlanInfo>,
    length: usize,
}

'''),
    ("            reserve_key: false,\n        })\n    }\n}\n\n", r'''            reserve_key: false,
            left: Vec::new(),
            length: 0,
        })
    }
}

'''),
    ("        self.vbr.plan_window(window);\n    }\n\n", r'''        self.vbr.plan_window(window);
        self.left.clear();
        let method = std::env::var("SPLOT_RC_TRIAL").unwrap_or_default();
        let trial = method.as_str();
        let end = window.iter().map(|f| f.display_index.saturating_add(1)).max().unwrap_or(0);
        let close = window.first().is_some_and(|f| {
            !f.is_screen && f.frame_index > 1 && end >= f.group_end
        }) && window.iter().all(|f| f.frame_type == FrameType::Inter)
            && window.iter().any(|f| f.layer > 0) && window.len() > 1;
        if !close || trial.is_empty() || matches!(trial, "head" | "direct" | "tail" | "release" | "alone" | "lightkey" | "prior") {
            return;
        }
        let fine = match trial {
            "early4" | "push" | "mix4" | "refs" | "shape" | "firm" => 4,
            "early8" | "both" => 8,
            _ => 0,
        };
        if fine > 0 {
            let frame = self.vbr.frame_bits;
            let target = i64::try_from(window.len()).unwrap_or(i64::MAX).saturating_mul(frame as i64);
            let budget = target.saturating_sub(self.vbr.drift).max(0) as u64;
            let estimate = window.iter().fold(0u64, |sum, f| {
                let q = with_offset(self.vbr.base, f.qindex_offset, f.bit_depth);
                sum.saturating_add(self.vbr.predict(f, q))
            });
            let delta = log2_q8(budget.saturating_add(frame)) - log2_q8(estimate.saturating_add(frame));
            let amount = (delta * fine / 256).clamp(0, 10) as u16;
            self.vbr.base = self.vbr.base.saturating_sub(amount).max(1);
        }
        if !matches!(trial, "early4" | "early8") {
            self.left.extend(window.iter().rev().copied());
            self.length = self.left.len();
        }
    }

'''),
    ("        let mut qindex = self.vbr.frame_qp(info);\n", r'''        let mut qindex = self.vbr.frame_qp(info);
        if self.left.last().is_some_and(|f| f.frame_index == info.frame_index) {
            let method = std::env::var("SPLOT_RC_TRIAL").unwrap_or_default();
            let trial = method.as_str();
            let n = self.left.len();
            let frame = self.vbr.frame_bits;
            let spent = self.vbr.drift.saturating_add(self.pending);
            let budget = (n as i64).saturating_mul(frame as i64).saturating_sub(spent).max(0) as u64;
            let estimate = self.left.iter().fold(0u64, |sum, f| {
                let q = with_offset(self.vbr.base, f.qindex_offset, f.bit_depth);
                sum.saturating_add(self.vbr.predict(f, q))
            });
            let (strength, floor, limit) = match trial {
                "least" => (2, 0, 3),
                "light" | "mix4" => (4, 0, 4),
                "plain" | "before" => (6, 0, 6),
                "soft" | "push" => (4, 1, 4),
                "firm" | "response" => (10, 1, 8),
                "wide" => (12, 2, 10),
                "shield" => (12, 4, 10),
                "shape" | "refs" | "layers" if info.layer > 2 => (4, 1, 4),
                _ => (8, 1, 6),
            };
            let margin = frame.saturating_mul(floor);
            let delta = log2_q8(estimate.saturating_add(margin)) - log2_q8(budget.saturating_add(margin));
            let mut shift = (delta * strength / 256).clamp(-limit, limit) as i16;
            if matches!(trial,"borrow"|"shape") {
                shift = shift.min(0);
            }
            if matches!(trial,"repay") {
                shift = shift.max(0);
            }
            if trial == "strict" && info.layer > 2 {
                shift = 0;
            }
            if n < self.length {
                qindex = qindex.saturating_add_signed(shift).clamp(1, max_qindex(info.bit_depth));
                if std::env::var_os("SPLOT_RC_TRACE").is_some() {
                    eprintln!("RCwave {} {n} {spent} {budget} {estimate} {shift} {qindex}", info.frame_index);
                }
            }
            self.left.pop();
        }
'''),
]


def build_trials():
    with tempfile.TemporaryDirectory(dir=out) as folder:
        src = Path(folder)
        with subprocess.Popen(["git", "archive", "--format=tar", "HEAD"], stdout=subprocess.PIPE) as archive:
            subprocess.run(["tar", "-xf", "-", "-C", src], stdin=archive.stdout, check=True)
        if archive.returncode:
            raise RuntimeError("git archive failed")
        path = src / "crates/splot-encode/src/rate_control.rs"
        text = path.read_text()
        for old, new in trial_regions:
            assert text.count(old) == 1, old[:80]
            text = text.replace(old, new)
        path.write_text(text)
        target = src / "target"
        subprocess.run(["cargo", "build", "--release", "-p", "splot-cli", "--locked",
                        "--target-dir", target], cwd=src, check=True)
        dest = out / "splot-development"
        shutil.copy2(target / "release" / "splot", dest)
        print("RCbinary", "development", digest(path), digest(dest), flush=True)
        return dest


study = build_trials()

print("Checking closed-loop response and reference quality.", flush=True)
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
compressed(panel, ("aerial", "bees", "ocean"))
generated()

import http.client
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




jobs = {}
def test(point, variants, trace=()):
    for v in variants.split():
        job = (*point, v)
        jobs[job] = 1
        if v in trace:
            tracing.add(job)


def batch(label):
    print("RCstart", label, len(jobs), flush=True)
    results = run(jobs)
    frame_pairs(results)
    print("RCdone", label, len(jobs), flush=True)
    jobs.clear()
    tracing.clear()


def calibrate(clips, lengths, preset, rc, variants, traces):
    rows = run((k, "crf", preset, n, q, "base") for k in clips for n in lengths for q in (22, 28, 34, 40, 46))
    for j, (d, _, _) in enumerate(rows):
        if j % 2:
            order = " ".join(variants.split()[::-1])
        else:
            order = variants
        test((d[0], rc, preset, d[3], d[-1]["target"]), order, traces if d[4] in (28, 40) else ())


variants = "base head direct tail alone before early4 early8 light damp response wide push firm refs shape strict"
test(("lanczos", "cbr", 6, 49, 692), variants, variants.split())
modes["multi"] = ("cbr", ["--keyint", "32"], 1000, 500)
compressed({"trees": "TreesAndGrass_1920_1080_30fps_8bit_qp135_130f.ivf"}, ["trees"])
test(("trees", "multi", 6, 129, 50), "base head direct", ("base", "head", "direct"))
batch("opening")
new = {
    "dance": "RitualDance_1920x1080_60fps_10bit_420_qp135_600f.ivf",
    "panel": "MixedCoding_NewsIntroAnchor_1280x720_2997fps_qp135_130f.ivf",
    "quad": "Shaky_Quad_1920x1080_30fps_globalmotion_qp135_130f.ivf",
    "vidyo": "vidyo3_720p_60fps_qp135_600f.ivf"
}
for key, sample in new.items():
    try:
        compressed({key: sample}, ())
    except Exception as err:
        print("RCmissing", key, str(err)[:110])
extras = []
for k in ("news", "hall", "tempete"):
    try:
        raw_sample(k, "y4m/" + k + "_cif.y4m")
        extras.append(k)
    except Exception as err:
        print("RCmissing", k, str(err)[:110])


for label, keys in [("primary", list(dev)+list(panel)), ("extended", list(new)+extras)]:
    calibrate([k for k in keys if k in sources], [33, 49], 6, "cbr", variants, ("direct", "damp", "firm"))
    batch(label)
for c, target in [("aerial", 257), ("bees", 173), ("ocean", 33), ("change", 646), ("cuts", 145)]:
    for t in (target//2, target, 2*target):
        test((c, "multi", 6, 129, t), "base head direct light damp push refs response")
batch("multi")
fast = "base head basic sixth smoothrun softkey lighter narrow"
for p in (8, 10):
    calibrate([k for k in ("aerial", "d", "dance") if k in sources], [49], p, "vbr", fast, ("basic", "smoothrun"))
batch("depth")
fetch([roller])
sources["roller"] = work / "roller-33.y4m"
decode(roller, sources["roller"], 33)
for c in ("drive", "roller"):
    for p in (8, 10):
        for t in (1000, 2500, 5000, 10000):
            variants = "basic smoothrun" if p == 8 else "basic sixth smoothrun lighter"
            test((c, "vbr", p, 33, t), variants, ("basic", "smoothrun"))
batch("highdepth")

print("RCcomplete", flush=True)
