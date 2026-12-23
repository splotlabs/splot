# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Run one native Auto training comparison (ENC-PERF-HARNESS)."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import re
import shutil
import statistics
import struct
import subprocess
import tempfile
from threading import Event
import time
import tomllib

import auto_corpus as corpus
import kernel_linux as linux
import kernel_macos as mac
from kernel_provenance import load


def command(*args):
    return subprocess.check_output(args, text=True, stderr=subprocess.PIPE).strip()


def compact(data):
    return json.dumps(data, sort_keys=True, allow_nan=False, separators=(",", ":"))


def topology(host, threads):
    cores = {}
    for cpu in host["eligible_cpus"]["p"]:
        info = linux.core_location("p", cpu, host["allowed_cpus"], host["topology"])
        if info["status"] != "selected":
            raise ValueError(f"Unknown topology for CPU {cpu}.")
        cores.setdefault((info["package_id"], info["core_id"]), cpu)
    efficient = host["eligible_cpus"]["e"]
    p_count = min(threads, 6)
    e_count = threads - p_count
    if len(cores) < p_count or len(efficient) < e_count:
        raise ValueError(f"Give the runner access to {p_count} P-cores and {e_count} E-cores.")
    return list(cores.values())[:p_count] + efficient[:e_count]


def machine(binaries, threads):
    if platform.system() == "Darwin":
        data = mac.preflight(binaries)
        if (data["status"] != "ok" or mac.sysctl_flag("kern.hv_vmm_present") is True
                or set(data["binary_architectures"].values()) != {"arm64"}):
            raise ValueError("Use native arm64 binaries on an Apple M2 Max.")
        return dict(data, worker_count=threads, memory=mac.sysctl("hw.memsize"),
                    p_cores=mac.sysctl("hw.perflevel0.physicalcpu"),
                    e_cores=mac.sysctl("hw.perflevel1.physicalcpu"))
    if platform.system() != "Linux":
        raise ValueError("Run on native macOS or Linux.")
    data = linux.preflight("p")
    if (data["architecture"] != "x86_64" or "hypervisor" in data["available_features"]
            or not {"fma", "avx2"}.issubset(data["available_features"])
            or len(data["cpu_model"]) != 1 or not re.search(r"\bi7-12700H\b", data["cpu_model"][0])
            or any("x86-64" not in command("file", "-Lb", path) for path in binaries.values())):
        raise ValueError("Use native x86-64 binaries on a physical Core i7-12700H.")
    cpus = topology(data, threads)
    return dict(data, worker_count=threads, affinity=cpus, toolchain=command("rustc", "-vV"),
                memory=os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE"))


def context(host):
    if "affinity" in host:
        return linux.power_snapshot(host["affinity"][0])
    return dict(mac.context_snapshot(), thermal=mac.probe("/usr/bin/pmset", "-g", "therm"))


def commands(case):
    if case == "observer":
        return [("a", "before", 6), ("off", "after", 6), ("observe", "probe", 6),
                ("legacy", "probe", 6), ("b", "before", 6)]
    return [("a", "before", 6), ("p5", "before", 5), ("p7", "before", 7),
            ("observe", "probe", 6), ("legacy", "probe", 6),
            ("time5", "probe", 5), ("time7", "probe", 7), ("b", "before", 6)]


def schedule(case):
    runs = commands(case)
    for variant in runs[:-1]:
        yield 0, variant
    for pair in range(1, 5):
        for variant in runs if pair % 2 else reversed(runs):
            yield pair, variant


def watch_jobs(pid, start, stop):
    readings = []
    while not stop.is_set():
        offset = time.monotonic_ns() - start
        readings.append(dict(offset_ns=offset, concurrent=competing_jobs(pid)))
        stop.wait(1)
    return readings


def measure(record, host, log, cwd=None, monitor=False):
    args = record["argv"]
    mode = record.get("report")
    env = dict(os.environ, SPLOT_SIMD="auto", LC_ALL="C")
    env.pop("SPLOT_SEARCH_REPORT", None)
    if mode:
        env["SPLOT_SEARCH_REPORT"] = mode
    tool = Path(args[0]).name
    if "affinity" in host:
        args = ["taskset", "--cpu-list", ",".join(map(str, host["affinity"])), *args]
    with log.open("wb") as stream, ThreadPoolExecutor(max_workers=1) as pool:
        stop = Event()
        start = time.monotonic_ns()
        with subprocess.Popen(args, cwd=cwd, env=env, stdout=subprocess.DEVNULL, stderr=stream) as child:
            try:
                readings = pool.submit(watch_jobs, child.pid, start, stop) if monitor else None
                _, status, usage = os.wait4(child.pid, 0)
                elapsed = time.monotonic_ns() - start
                child.returncode = os.waitstatus_to_exitcode(status)
            except BaseException:
                child.kill()
                raise
            finally:
                stop.set()
    record.update(returncode=child.returncode, process_ns=elapsed,
                  peak_rss_bytes=usage.ru_maxrss * (1 if host.get("system") == "Darwin" else 1024),
                  cpu_ns=round((usage.ru_utime + usage.ru_stime) * 1e9))
    if readings is not None:
        record["activity"] = readings.result()
    if child.returncode:
        raise RuntimeError(f"{tool} failed. Read {log.name} in the output directory.")


def ivf(path, frames):
    with path.open("rb") as stream:
        header = stream.read(32)
        if len(header) != 32 or header[:12] != b"DKIF\x00\x00\x20\x00AV02":
            raise ValueError("The encoder did not produce AV2 IVF.")
        packets = hashlib.sha256()
        size = 0
        for index in range(frames):
            block = stream.read(12)
            if len(block) != 12:
                raise ValueError("A packet header is missing.")
            n, display = struct.unpack("<IQ", block)
            if not n or display != index or n > path.stat().st_size - stream.tell():
                raise ValueError("Check the IVF packet timestamp and payload length.")
            size += n
            packets.update(stream.read(n))
        if stream.read(1):
            raise ValueError("The IVF file has extra data.")
    return size * 8, packets.hexdigest()


def events(path, frames):
    rows = [load(line) for line in path.read_text().splitlines() if line.startswith('{"event":')]
    if (not rows or rows[0]["event"] != "run" or rows[0]["frames"] != frames
            or any(r["event"] not in ("source", "attempt") for r in rows[1:])):
        raise ValueError("The run record is missing or incomplete. Build with search-observer.")
    run = rows[0]
    sources = [r for r in rows[1:] if r["event"] == "source"]
    trials = [r for r in rows[1:] if r["event"] == "attempt"]
    if [r["display"] for r in sources] != list(range(frames)):
        raise ValueError("Source observations are missing or out of order.")
    expected = {(r["generation"], r["display"]) for r in sources}
    committed = set()
    retry = 0
    graph = [[r["generation"], r["display"], r["show_slot"]] for r in sources]
    pending = None
    for r in trials:
        key = r["generation"], r["display"]
        if (key not in expected or key in committed or r["retry"] != retry
                or (pending is not None and pending != key) or r["coding"] != len(committed)):
            raise ValueError("The coding attempts do not match the input.")
        if r["recoded"]:
            pending = key
            retry += 1
        else:
            pending = None
            committed.add(key)
            retry = 0
        if r["tip"] and not r["shown"]:
            raise ValueError("A hidden frame has a TIP output.")
        if run["mode"] == "Observe":
            replaced = r["tip"] or r["recoded"]
            if r["Written"] != r["Replaced" if replaced else "Committed"] or any(r["Committed" if replaced else "Replaced"]):
                raise ValueError("A replaced or committed block count differs.")
        graph.append([r[k] for k in ("generation", "display", "coding", "retry", "qindex", "recoded", "tip",
                                     "type", "layer", "shown", "implicit", "slots", "refresh", "wave", "jobs",
                                     "overlap", "horizon", "window", "tpl", "filtered")])
    repeats = {(r["generation"], r["display"]) for r in sources if r["show_slot"] >= 0}
    hidden = {(r["generation"], r["display"]) for r in trials if not r["shown"] and not r["recoded"]}
    if retry or expected != committed | repeats or committed & repeats != hidden or not trials:
        raise ValueError("The encoder did not finish every input.")
    latencies = sorted(r["packet_ns"] - r["submit_ns"] for r in sources)
    if (latencies[0] < 0 or run["wall_ns"] <= 0 or sources[0]["submit_ns"] < 0
            or sources[-1]["packet_ns"] > run["wall_ns"]
            or any(a[k] > b[k] for a, b in zip(sources, sources[1:]) for k in ("submit_ns", "packet_ns"))):
        raise ValueError("The packet timestamps are inconsistent.")
    timing = dict(wall_ns=run["wall_ns"], first_packet_ns=min(r["packet_ns"] for r in sources),
                  p50_ns=latencies[math.ceil(0.50 * frames) - 1], p99_ns=latencies[math.ceil(0.99 * frames) - 1],
                  peak_queue=run["peak_queue"], retries=sum(r["recoded"] for r in trials),
                  fps=frames * 1e9 / run["wall_ns"], plan_sha256=hashlib.sha256(compact(graph).encode()).hexdigest())
    if run["mode"] == "Observe":
        work = [{k: v for k, v in r.items() if k != "motion_setup_ns"} for r in trials]
        timing["work_sha256"] = hashlib.sha256(compact(work).encode()).hexdigest()
    return timing, rows


@contextmanager
def save_record(stream, record):
    try:
        yield
    except BaseException as error:
        if "status" not in record:
            record.update(status="failed", failure=type(error).__name__)
        raise
    else:
        record.setdefault("status", "passed")
    finally:
        stream.write(compact(record) + "\n")
        stream.flush()


def verify(clip, identity, settings, host, work, checks):
    preset = identity["preset"]
    source = identity["input"] + ".y4m"
    path = f"p{preset}.ivf"
    raw, recon = work / "avm.yuv", work / "recon.y4m"

    @contextmanager
    def check(phase, argv, mode=None, **data):
        record = dict(identity, run_id=f"{identity['run_id']}-{phase}", phase=phase, argv=argv,
                      report=mode, **data)
        with save_record(checks, record):
            measure(record, host, work / f"{phase}.log", work)
            yield record

    with check("strict", ["./splot-before", "validate", "--strict", "--summary-only", path]):
        pass
    with check("avm", ["./avmdec", "--threads=1", "--rawvideo", "-o", raw.name, path]) as row:
        reconstruction = row["reconstruction_sha256"] = corpus.digest(raw)
    with check("decode", ["./splot-before", "decode", path, "--threads", str(identity["threads"]),
                          "--output-format", "y4m", "-o", recon.name]):
        width, height = clip["size"]
        length = corpus.frame_bytes(clip)
        with raw.open("rb") as oracle, recon.open("rb") as output:
            fields = output.readline().split()
            if (not fields or fields[0] != b"YUV4MPEG2" or f"W{width}".encode() not in fields
                    or f"H{height}".encode() not in fields or (b"C420p10" in fields) != (clip["format"] == "420p10")):
                raise ValueError("The decoded Y4M format differs from the source.")
            for i in range(identity["frames"]):
                if corpus.read_frame(output, length) != oracle.read(length):
                    raise ValueError(f"Splot and AVM output differ at frame {i}.")
            if output.read(1) or oracle.read(1):
                raise ValueError("The decoder output contains extra samples.")
    raw.unlink()
    model = "vmaf_4k_v0.6.1" if width >= 3840 else "vmaf_v0.6.1"
    result = work / "scores.json"
    with check("quality", ["vmaf", "-r", source, "-d", recon.name, "-m", f"version={model}",
                           "--feature", "float_ms_ssim", "--feature", "psnr=enable_mse=true", "--threads", "1",
                           "--json", "--quiet", "-o", result.name]) as row:
        report = json.loads(result.read_text())
        if (report["version"] != "3.2.0"
                or [r["frameNum"] for r in report["frames"]] != list(range(identity["frames"]))):
            raise ValueError("Check the libvmaf version and the number of frames.")
        quality = row["quality"] = scores(clip, [r["metrics"] for r in report["frames"]])
    recon.unlink()
    stream, verified = work / "run.ivf", work / "checked.yuv"
    mode = "observe" if preset == 6 else "legacy"
    with check("hash-encode", ["./splot-probe", "encode", source, "--preset", str(preset), *settings,
                               "--frame-hash", "frame", "-o", stream.name], mode) as row:
        digest = row["hash_stream_sha256"] = corpus.digest(stream)
    with check("hash-verify", ["./avmdec", "--threads=1", "--verify=fatal", "--rawvideo", "-o",
                               verified.name, stream.name], hash_stream_sha256=digest):
        if corpus.digest(verified) != reconstruction:
            raise ValueError(f"The encoder hash check changed the P{preset} reconstruction.")
    stream.unlink()
    verified.unlink()
    return dict(reconstruction_sha256=reconstruction, model=model, avm_equal=True, hash_stream_sha256=digest, **quality)


def scores(clip, metrics):
    peak = 1023 if clip["format"] == "420p10" else 255
    result = {}
    excluded = {}
    for plane in ("y", "cb", "cr"):
        name = f"psnr_{plane}"
        errors = [m.get(f"mse_{plane}") for m in metrics]
        if any(e is None or not math.isfinite(e) or e < 0 for e in errors):
            excluded[name] = "A frame error is missing or invalid."
            continue
        if (error := statistics.mean(errors)) > 0:
            result[name] = 10 * math.log10(peak * peak / error)
        else:
            excluded[name] = "Zero pooled error."
    for name, ceiling in (("float_ms_ssim", 1.0), ("vmaf", 100.0)):
        values = [m.get(name) for m in metrics]
        if any(v is None or not math.isfinite(v) for v in values):
            excluded[name] = "A frame score is missing or nonfinite."
        elif (mean := statistics.mean(values)) >= ceiling:
            excluded[name] = "The mean score is saturated."
        else:
            result[name] = mean
    result["vmaf_diagnostic_only"] = clip["class"] != "camera"
    result["excluded"] = excluded
    return result


def competing_jobs(ignore_pid=None):
    jobs = {"avmenc", "avmdec", "rustc", "rustdoc", "clippy-driver", "cargo", "splot", "studio_engine",
            "clang", "ffmpeg", "vmaf", "xcodebuild", "SvtAv1EncApp", "SvtAv2EncApp", "svtav2"}
    count = 0
    for line in command("ps", "-A", "-o", "pid=,pcpu=,comm=").splitlines():
        pid, cpu, path = line.split(None, 2)
        if int(pid) == ignore_pid:
            continue
        name = Path(path).name
        if (name in jobs or name.startswith(("splot-", "splot_"))) and float(cpu.replace(",", ".")) >= 10:
            count += 1
    return count


def snapshot(host):
    return dict(context(host), concurrent=competing_jobs())


def conditions(snapshots, activity=()):
    problems = []
    if any(s["concurrent"] for s in snapshots) or any(s["concurrent"] for s in activity):
        problems.append("concurrent")
    if "thermal" in snapshots[0]:
        if any(s["power_source"] != "AC Power" or s["power_mode"] is None
               or s["power_mode"] != snapshots[0]["power_mode"] for s in snapshots):
            problems.append("power")
        if any(not s["thermal"] or any(line and not line.startswith("Note: No ")
               for line in s["thermal"].splitlines()) for s in snapshots):
            problems.append("thermal")
    else:
        def policy(s):
            f = s.get("frequency", {})
            return [s.get("intel_pstate/no_turbo"), f.get("scaling_governor"), f.get("energy_performance_preference")]
        if any(1 not in s.get("external_power_online", []) or policy(s) != policy(snapshots[0])
               or not s.get("frequency") for s in snapshots):
            problems.append("power")
        if any(not s.get("thermal_throttle") or s["thermal_throttle"] != snapshots[0]["thermal_throttle"]
               for s in snapshots):
            problems.append("thermal")
    return problems


def profile_counts(lines):
    grouped = 0
    header = operations = None
    for line in lines:
        if line.startswith("High water mark of allocated heap + VM memory:"):
            header = re.match(r"\s*((\d+(?:[.,]\d+)?)\s+([kKMGT]?)B)\b", line.partition(":")[2])
        if entry := re.match(r"^\d+ calls? for (\d+) bytes?:", line):
            grouped += int(entry[1])
        if totals := re.search(r"Total heap \+ VM memory operations:\s+[\d,.]+\s+allocations:\s+([\d,.]+)", line):
            operations = int(re.sub(r"[,.]", "", totals[1]))
    if not (header and grouped and operations):
        raise ValueError("Check the high water mark, stack groups and allocation count in the profile.")
    number = header[2].replace(",", ".")
    value = float(number)
    if value <= 0:
        raise ValueError("Check the high water mark in the profile.")
    unit = 1024 ** ("", "K", "M", "G", "T").index(header[3].upper())
    resolution = math.ceil(unit / 10 ** len(number.partition(".")[2]))
    return dict(peak_live_bytes=round(value * unit), peak_live_resolution_bytes=resolution,
                peak_live_display=header[1], grouped_live_bytes=grouped, allocations=operations, allocation_scope="heap+VM")


def profile(args, mode, work):
    graph = work / "run.memgraph"
    log = work / "profile.log"
    env = dict(os.environ, SPLOT_SIMD="auto", LC_ALL="C", MallocStackLogging="full",
               MallocStackLoggingDirectory=str(work))
    env.pop("SPLOT_SEARCH_REPORT", None)
    if mode:
        env["SPLOT_SEARCH_REPORT"] = mode
    with log.open("wb") as stream:
        subprocess.run(["/usr/bin/leaks", "--fullStackHistory", f"--outputGraph={graph}", "--atExit", "--", *args],
                       cwd=work, env=env, stdout=stream, stderr=stream, check=True)
    with subprocess.Popen(["/usr/bin/malloc_history", graph, "-highWaterMark", "-allBySize"],
                          stdout=subprocess.PIPE, text=True) as child:
        stats = profile_counts(child.stdout)
    if child.returncode:
        raise RuntimeError("The allocation history is incomplete.")
    graph.unlink()
    return stats


def comparison(rows):
    samples = [s for s in rows if s["status"] == "timed"]
    groups = [{s["variant"]: s for s in samples if s["pair"] == p} for p in range(1, 5)]
    if (len(samples) != 4 * len(groups[0]) or not all(
            set(g) == set(groups[0]) and {"a", "b", "legacy", "observe"} <= set(g) for g in groups)):
        raise ValueError("Four complete pairs with both anchors are necessary.")
    med = statistics.median
    anchor = [[g[v]["process_ns"] for v in ("a", "b")] for g in groups]
    noise = med(abs(y - x) * 100 / x for x, y in anchor)
    first = med(anchor[0] + anchor[1])
    drift = (med(anchor[2] + anchor[3]) - first) * 100 / first
    activity = (a for r in rows for field in ("activity", "decode_activity") for a in r.get(field, ()))
    flags = conditions([rows[0]["snapshots"][0]] + [r["snapshots"][-1] for r in rows], activity)
    if noise > 2:
        flags.append("A/A")
    if abs(drift) > 2:
        flags.append("drift")
    medians = {}
    deltas = {}
    for key in groups[0]:
        medians[key] = {field: med(g[key][field] for g in groups)
                        for field in ("process_ns", "process_fps", "cpu_ns", "peak_rss_bytes", "decode_ns", "wall_ns",
                                      "fps", "first_packet_ns", "p50_ns", "p99_ns", "peak_queue", "retries")
                        if field in groups[0][key]}
        values = [100 * (g[key]["process_ns"] / med(anchors) - 1) for g, anchors in zip(groups, anchor)]
        deltas[key] = paired(values)
    observed = [100 * (g["observe"]["wall_ns"] / g["legacy"]["wall_ns"] - 1) for g in groups]
    return dict(flags=flags, aa_pct=noise, drift_pct=drift, medians=medians,
                process_delta_pct=deltas, observer_wall_delta_pct=paired(observed))


def paired(values):
    rng = random.Random(2654)
    draws = sorted(statistics.median(rng.choices(values, k=len(values))) for _ in range(10_000))
    return dict(median=statistics.median(values), forward=statistics.median(values[::2]),
                reverse=statistics.median(values[1::2]), interval=[draws[249], draws[9749]])


def provenance(args, manifest, binaries, host):
    avm = subprocess.run([binaries["avmdec"], "--help"], capture_output=True, text=True)
    identity = next((line.strip() for line in (avm.stdout + avm.stderr).splitlines()
                     if "AOMedia Project AV2 Decoder" in line), "")
    if "g" + manifest["avm_revision"][:10] not in identity:
        raise ValueError("Build avmdec from the manifest revision.")
    version = subprocess.check_output(["vmaf", "--version"], text=True, stderr=subprocess.STDOUT).strip()
    if version != "3.2.0":
        raise ValueError("Use libvmaf 3.2.0.")
    if any(os.environ.get(key) for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")):
        raise ValueError("Build and run with the repository Rust flags.")
    build = {}
    for key in ("before", "after", "probe"):
        rev = args.base if key == "before" else args.head
        if not re.fullmatch("[0-9a-f]{40}", rev) or command("git", "rev-parse", "--verify", rev + "^{commit}") != rev:
            raise ValueError(f"Supply the exact {key} commit SHA.")
        argv = ["cargo", "fast"]
        if key == "probe":
            encoder = tomllib.loads(command("git", "show", f"{rev}:crates/splot-encode/Cargo.toml"))
            if "search-observer" not in encoder.get("features", {}):
                raise ValueError("Set --head to a commit that declares splot-encode/search-observer.")
            argv += ["--features", "splot-encode/search-observer", "--target-dir", "target/search-observer"]
        build[key] = dict(commit=rev, argv=argv, version=command(binaries[key], "--version"))
        for path in ("Cargo.lock", ".cargo/config.toml", "rust-toolchain.toml"):
            data = subprocess.check_output(["git", "show", f"{rev}:{path}"])
            build[key][path] = hashlib.sha256(data).hexdigest()
    clocks = dict(process_ns="All unprofiled runs, including startup, report output and process exit.",
                  wall_ns="Probe only. Creation through drain. The legacy report supplies stock-policy latency.",
                  peak_live_bytes="Reported heap and VM peak. Use the display resolution. Stack totals are diagnostic." if args.profile else "No allocation profile requested.",
                  decode_ns="Stock decode --output-format raw --threads T -o - with stdout discarded.",
                  quality="One strict validation and AVM comparison per identical IVF. Separate --frame-hash frame check.",
                  missing="Profiles have no timing. Unmodified releases have no internal event, queue or retry counters.")
    return dict(measurements=clocks, protocol=manifest["version"], manifest_sha256=corpus.digest(corpus.MANIFEST),
                driver_sha256=corpus.digest(Path(__file__)), split="train", case=args.case, build=build,
                build_source="The caller supplies the binaries and revisions. The runner does not build the binaries.",
                flags="native release, .cargo/config.toml", cargo=command("cargo", "-V"), host=host,
                avm_revision=manifest["avm_revision"], avm=identity, vmaf=version,
                sha256={k: corpus.digest(v) for k, v in binaries.items()}, limits=manifest["limits"],
                simd_policy="auto", timestamp=datetime.now(timezone.utc).isoformat())


def batch(args, manifest, binaries, host, work, samples, frames, checks):
    clip = manifest["train"][args.input]
    source = args.media / f"{args.input}.y4m"
    count = manifest["frames"]
    stream = work / "run.ivf"
    log = work / "encode.log"
    for binary, path in binaries.items():
        (work / (binary if binary == "avmdec" else "splot-" + binary)).symlink_to(path)
    (work / source.name).symlink_to(source.resolve())
    identity = {"input": args.input, "input_sha256": clip["sha256"], "title": clip["title"], "class": clip["class"],
                "threads": args.threads, "crf": args.crf, "frames": count, "graph": "continuous",
                "seed": None, "repeat": args.repeat}
    settings = ["--threads", str(args.threads), "--limit", str(count), "--crf", str(args.crf)]
    outputs = {}
    plans = {}
    records = []
    start_context = snapshot(host)
    variants = list(schedule(args.case))
    if args.profile:
        variants.extend((-1, spec) for spec in commands(args.case)[:-1])
    batch_id = f"{args.case}-{args.input}-t{args.threads}-q{args.crf}-r{args.repeat}"
    for index, (pair, (name, binary, preset)) in enumerate(variants):
        mode = ("observe" if name == "observe" else "legacy") if binary == "probe" else None
        run_id = f"{batch_id}-{index}"
        argv = [f"./splot-{binary}", "encode", source.name, "--preset", str(preset), *settings, "-o", stream.name]
        record = dict(identity, run_id=run_id, pair=pair, order=index, variant=name, preset=preset, report=mode,
                      argv=argv)
        with save_record(samples, record):
            if pair < 0:
                record.update(profile(argv, mode, work))
            else:
                record["snapshots"] = [start_context]
                measure(record, host, log, work, monitor=True)
                record["process_fps"] = count * 1e9 / record["process_ns"]
                if mode:
                    timing, rows = events(log, count)
                    if rows[0]["mode"].lower() != mode:
                        raise ValueError("The search report has the wrong mode.")
                    for field in ("plan_sha256", "work_sha256"):
                        if field in timing and plans.setdefault((preset, field), timing[field]) != timing[field]:
                            raise ValueError(f"The {field} value changed at P{preset}.")
                    record.update(timing, simd=rows[0]["simd"])
                    if timing["wall_ns"] > record["process_ns"]:
                        raise ValueError("The reported wall time exceeds the process time.")
                    for row in rows:
                        frames.write(compact(dict(row, run_id=run_id)) + "\n")
                    frames.flush()
            digest = corpus.digest(stream)
            payload, packet_hash = ivf(stream, count)
            record.update(ivf_sha256=digest, packet_sha256=packet_hash, payload_bits=payload,
                          bps=payload * clip["fps"] / count)
            if preset not in outputs:
                copy = work / f"p{preset}.ivf"
                copy.hardlink_to(stream)
                outputs[preset] = digest
            elif digest != outputs[preset]:
                raise ValueError(f"The {name} packet bytes changed at P{preset}.")
            record["status"] = "profile" if pair < 0 else "warm" if pair == 0 else "timed"
            if pair >= 0:
                decode = ["./splot-before", "decode", stream.name, "--output-format", "raw",
                          "--threads", str(args.threads), "-o", "-"]
                row = dict(identity, run_id=f"{run_id}-decode", encode_run_id=run_id, phase="scheduled-decode",
                           preset=preset, ivf_sha256=digest, argv=decode)
                with save_record(checks, row):
                    measure(row, host, work / "decode.log", work, monitor=True)
                record.update(decode_argv=decode, decode_ns=row["process_ns"], decode_activity=row["activity"])
                start_context = snapshot(host)
                record["snapshots"].append(start_context)
        stream.unlink()
        records.append(record)
        print(run_id, record["status"], name, record.get("process_ns", "-"), flush=True)

    scores_by_preset = {}
    for preset, digest in outputs.items():
        stream_id = dict(identity, run_id=f"{batch_id}-p{preset}", preset=preset, ivf_sha256=digest)
        scores_by_preset[preset] = verify(clip, stream_id, settings, host, work, checks)
    for record in records:
        record.update(scores_by_preset[record["preset"]])
    return records


def main():
    manifest = corpus.catalog()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", required=True, choices=["baseline", "observer"])
    parser.add_argument("--input", required=True, choices=manifest["baseline"])
    parser.add_argument("--threads", required=True, type=int, choices=manifest["threads"])
    parser.add_argument("--crf", required=True, type=int, help="Use the manifest grid or a supplemental CRF.")
    parser.add_argument("--repeat", type=int, choices=[0, 1], default=0)
    parser.add_argument("--profile", action="store_true", help="Collect separate macOS allocation histories.")
    for key in ("media", "output", "before", "after", "probe", "avmdec"):
        parser.add_argument("--" + key, required=True, type=Path)
    for key in ("base", "head"):
        parser.add_argument("--" + key, required=True)
    args = parser.parse_args()
    if not 1 <= args.crf <= 63:
        parser.error("Use a CRF from 1 to 63.")
    binaries = {k: getattr(args, k).resolve() for k in ("before", "after", "probe", "avmdec")}
    host = machine(binaries, args.threads)
    if args.profile and host.get("system") != "Darwin":
        parser.error("Use a separate allocation profiler on Linux.")
    clip = manifest["train"][args.input]
    if corpus.digest(args.media / f"{args.input}.y4m") != clip["sha256"]:
        parser.error("The training input hash differs. Prepare it again in an empty directory.")
    info = provenance(args, manifest, binaries, host)
    root = args.output.resolve()
    root.mkdir(parents=True)
    (root / "run.json").write_text(json.dumps(info, indent=2, allow_nan=False) + "\n")
    raw = root / "samples.jsonl"
    with (tempfile.TemporaryDirectory(dir=root) as work, raw.open("w") as samples,
          (root / "frames.jsonl").open("w") as frames, (root / "validation.jsonl").open("w") as checks):
        try:
            records = batch(args, manifest, binaries, host, Path(work), samples, frames, checks)
        except BaseException:
            for log in Path(work).glob("*.log"):
                shutil.copyfile(log, root / log.name)
            raise
    updated = root / "complete.jsonl"
    updated.write_text("".join(compact(r) + "\n" for r in records))
    updated.replace(raw)
    result = comparison([r for r in records if r["status"] != "profile"])
    (root / "summary.json").write_text(json.dumps(result, indent=2, allow_nan=False) + "\n")
    print("Flags", result["flags"], flush=True)


if __name__ == "__main__":
    main()
