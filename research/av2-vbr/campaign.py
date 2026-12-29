# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Run one offline AV2 point per new directory. No media or external binaries in CI."""

import argparse
import csv
import hashlib
import json
import math
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import time
from fractions import Fraction
from pathlib import Path

from measure import add_weighted, digest, ivf, rate_metrics, temporal, verify_input


def write_json(path, data):
    tmp = path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(data, indent=2, allow_nan=False) + "\n")
    tmp.replace(path)


def tool(name):
    binary = shutil.which(str(name))
    if not binary:
        raise ValueError(f"unavailable executable {name}")
    return str(Path(binary).resolve())


def header(file):
    fields = file.readline(4096).strip().split()
    if not fields or fields[0] != b"YUV4MPEG2":
        raise ValueError("not Y4M")
    tags = {s[:1]: s[1:] for s in fields[1:]}
    fmt = tags.get(b"C", b"420")
    if fmt not in (b"420", b"420jpeg", b"420mpeg2", b"420p10"):
        raise ValueError(f"unsupported Y4M profile {fmt}")
    if tags.get(b"I", b"p") not in (b"p", b"?"):
        raise ValueError("interlaced source")
    w, h = int(tags[b"W"]), int(tags[b"H"])
    fps = Fraction(*map(int, tags[b"F"].split(b":")))
    if min(w, h, fps) <= 0:
        raise ValueError("empty frame or invalid cadence")
    return {
        "width": w,
        "height": h,
        "fps": str(fps),
        "depth": 10 if fmt == b"420p10" else 8,
        "chroma": fmt.decode(),
        "full_range": b"XCOLORRANGE=FULL" in fields,
    }


def y4m(path, raw=False):
    """Check all display boundaries even for Y4M frame headers with tags."""
    with path.open("rb") as file:
        meta = header(file)
        w, h = meta["width"], meta["height"]
        frame_size = (w * h + 2 * ((w + 1) // 2) * ((h + 1) // 2)) * (
            2 if meta["depth"] == 10 else 1
        )
        n = 0
        data = hashlib.sha256()
        length = os.fstat(file.fileno()).st_size
        while file.tell() < length:
            start = file.readline(4096)
            if not start.endswith(b"\n") or start.split()[:1] != [b"FRAME"]:
                raise ValueError(f"bad Y4M frame {n}")
            if frame_size > length - file.tell():
                raise ValueError(f"truncated Y4M body {n}")
            if raw:
                data.update(file.read(frame_size))
            else:
                file.seek(frame_size, 1)
            n += 1
        if n == 0:
            raise ValueError("empty Y4M")
        return dict(meta, frames=n, **({"raw_sha256": data.hexdigest()} if raw else {}))


def commands(binary, params, source, data):
    p, rate, preset, k, threads = (
        params[f] for f in ("passes", "target_kbps", "preset", "keyint", "threads")
    )
    if p not in (1, 2) or min(k, rate, threads) <= 0:
        raise ValueError("bad mode, target, key interval or thread budget")
    engine = params["engine"]
    out = "out.ivf"
    if engine == "splot":
        cmd = [
            binary,
            "encode",
            source,
            "-o",
            out,
            "--bitrate",
            rate,
            "--preset",
            preset,
            "--keyint",
            k,
            "--threads",
            threads,
            "--progress",
            "on" if params.get("audit") else "off",
            "--content",
            params.get("content", "auto"),
        ]
        if p == 2:
            cmd.append("--two-pass")
        if params.get("fixed_keys"):
            cmd.append("--no-scene-cut")
        cmd += params.get("extra", [])
        return [list(map(str, cmd))]
    if engine == "svt":
        cmd = [
            binary,
            "-i",
            source,
            "-b",
            out,
            "--preset",
            preset,
            "--rc",
            1,
            "--tbr",
            rate,
            "--pred-struct",
            2,
            "--irefresh-type",
            2,
            "--keyint",
            k,
            "--passes",
            p,
            "--lp",
            params.get("lp", 1),
            "--progress",
            0,
            "--input-depth",
            data["depth"],
            "--color-range",
            int(data["full_range"]),
            "--tune",
            params.get("tune", 1),
        ]
        if p == 2:
            cmd += ["--stats", "pass.log"]
        return [list(map(str, cmd))]
    if engine == "nyav2":
        if data.get("full_range"):
            raise ValueError("unverified full-range signalling on nyav2")
        base = [
            str(binary),
            "-i",
            str(source),
            "--threads",
            str(threads),
            "--keyint",
            str(k),
            "--pred-structure",
            "ra",
            "--scd",
            "0",
            "--rc",
            "vbr",
            "--tbr",
            str(rate),
            "--preset",
        ]
        final = base + [str(preset), "-o", out]
        if p == 1:
            return [final]
        return [
            base + [str(params.get("analysis_preset", preset)), "--stats", "pass.log"],
            final + ["--stats-in", "pass.log"],
        ]
    if engine == "avm":
        cmd = [
            binary,
            "--codec=av2",
            "--good",
            "--ivf",
            "--end-usage=vbr",
            f"--passes={p}",
            f"--target-bitrate={rate}",
            f"--cpu-used={preset}",
            f"--threads={threads}",
            f"--kf-max-dist={k}",
            f"--kf-min-dist={k}",
            f"--bit-depth={data['depth']}",
            f"--input-bit-depth={data['depth']}",
            "--disable-warning-prompt",
            "--verbose",
        ]
        if p == 1:
            return [cmd + ["-o", out, str(source)]]
        return [cmd + ["--fpf=pass.log", f"--pass={j}", "-o", out, str(source)] for j in (1, 2)]
    raise ValueError(f"unknown encoder {engine}")


def read_pass_logs(root, engine, count):
    channels = ("stderr", "stdout") if engine in ("avm", "nyav2") else ("stderr",)
    return [
        "\n".join((root / f"encode{i + 1}.{ext}").read_text(errors="replace") for ext in channels)
        for i in range(count)
    ]


def verify_nyav2(stats, frames, summary):
    cols = ("display", "decode", "bits")
    seen = bytearray(frames)
    count = bits = 0
    with stats.open() as stream:
        if stream.readline().strip() != "nyav2-pass-stats 1":
            raise ValueError("unrecognized nyav2 statistics")
        records = csv.DictReader(stream, delimiter="\t")
        if not records.fieldnames or not set(cols).issubset(records.fieldnames):
            raise ValueError("missing nyav2 columns")
        for row in records:
            display, decode, size = (int(row[k]) for k in cols)
            if (
                decode != count
                or not 0 <= display < frames
                or seen[display]
                or size <= 0
                or size % 8
            ):
                raise ValueError("inconsistent nyav2 pass records")
            seen[display] = 1
            count += 1
            bits += size
    if count != frames or not re.search(
        rf"^{frames} pictures, {bits // 8} bytes ", summary, re.MULTILINE
    ):
        raise ValueError("nyav2 statistics disagree with encoder summary")


def check_passes(engine, passes, logs, stats_bytes, audit=False):
    joint = "\n".join(logs).lower()
    if engine == "nyav2" and (
        len(logs) != passes
        or not all(
            re.search(r"^\d+ pictures, \d+ bytes .*stream digest [\da-f]+,", log, re.MULTILINE)
            for log in logs
        )
    ):
        raise ValueError("nyav2 process summary absent")
    if passes == 1:
        if (
            len(logs) != 1
            or stats_bytes
            or "pass 2/2" in joint
            or re.search(r"num of coding passes\s*:\s*2", joint)
        ):
            raise ValueError("unexpected multi-pass evidence")
        return
    if "using 1-pass" in joint or "enforcing one-pass" in joint:
        raise ValueError("one-pass fallback")
    if engine in ("avm", "svt", "nyav2") and not stats_bytes:
        raise ValueError("no analysis statistics")
    if engine == "avm" and (
        len(logs) != 2
        or not all(
            re.search(rf"pass\s+{n}/2", log, re.IGNORECASE)
            or (
                re.search(r"Num of coding passes\s*:\s*2\b", log)
                and re.search(r"Stats file\s*:\s*pass\.log\b", log)
                and bool(re.search(r"^\s*Summary:", log, re.MULTILINE)) == (n == 2)
            )
            for n, log in enumerate(logs, 1)
        )
    ):
        raise ValueError("AVM pass evidence absent")
    needs_logs = engine == "svt" or (engine == "splot" and audit)
    if needs_logs and not re.search(r"pass 1/2.*pass 2/2", joint, re.DOTALL):
        raise ValueError("both pass logs required")


def run(cmd, root, name, timeout, cpus=()):
    if cpus:
        if len(set(cpus)) != len(cpus) or not set(cpus) <= os.sched_getaffinity(0):
            raise ValueError(f"invalid affinity {cpus}")
        cmd = [tool("taskset"), "-c", ",".join(map(str, cpus))] + cmd
    with (root / f"{name}.stdout").open("xb") as out, (root / f"{name}.stderr").open("xb") as err:
        start = time.monotonic()
        child = subprocess.Popen(cmd, cwd=root, stdout=out, stderr=err, start_new_session=True)

        def timed_out(signum, frame):
            raise TimeoutError(f"{name} exceeded {timeout} seconds")

        previous = signal.signal(signal.SIGALRM, timed_out)
        try:
            signal.setitimer(signal.ITIMER_REAL, timeout)
            _, code, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(code)
        except BaseException:
            if child.returncode is None:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
            raise
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0)
            signal.signal(signal.SIGALRM, previous)
        wall = time.monotonic() - start
        result = {
            "argv": cmd,
            "exit": child.returncode,
            "wall_s": wall,
            "cpu_s": usage.ru_utime + usage.ru_stime,
            "user_s": usage.ru_utime,
            "sys_s": usage.ru_stime,
            "peak_kib": usage.ru_maxrss // (1024 if sys.platform == "darwin" else 1),
        }
        write_json(root / f"{name}.json", result)
        if child.returncode != 0:
            raise ValueError(f"{name} failed ({child.returncode}), see {root}/{name}.stderr")
        return result


def encode(root, source, params, data):
    binary = tool(params["binary"])
    cpus = params.get("cpus", [])
    if cpus and len(cpus) != params["threads"]:
        raise ValueError("CPU set differs from thread budget")
    cmds = commands(binary, params, source, data)
    stats = root / "pass.log"
    if stats.exists() or (root / "out.ivf").exists():
        raise ValueError("stale statistics or output")
    sha = digest(binary)
    results = []
    pass_sha = None
    for i, cmd in enumerate(cmds):
        if i and (not stats.is_file() or stats.stat().st_size == 0):
            raise ValueError("first process produced no stats")
        name = f"encode{i + 1}"
        results.append(run(cmd, root, name, params.get("timeout", 1800), cpus))
        if not i and len(cmds) == 2 and stats.is_file():
            pass_sha = digest(stats)
        if i and digest(stats) != pass_sha:
            raise ValueError("pass statistics changed during consumption")
    logs = read_pass_logs(root, params["engine"], len(cmds))
    n = stats.stat().st_size if stats.is_file() else 0
    check_passes(params["engine"], params["passes"], logs, n, params.get("audit", False))
    if params["engine"] == "nyav2":
        if n:
            verify_nyav2(stats, data["frames"], logs[0])
        for log in logs:
            if not re.search(
                rf"^{data['frames']} pictures, .* {params['threads']} threads,", log, re.MULTILINE
            ):
                raise ValueError("unexpected nyav2 picture count or worker budget")
    return {
        "exe_sha256": sha,
        "processes": results,
        "wall_s": sum(r["wall_s"] for r in results),
        "cpu_s": sum(r["cpu_s"] for r in results),
        "peak_kib": max(r["peak_kib"] for r in results),
        "analysis_bytes": n,
        "stats_sha256": digest(stats) if n else None,
    }


def inspect(path):
    keys, hidden, display, qs, coded = [], 0, 0, [], 0
    immediate, implicit = 0, 0
    hidden_keys = []
    pending = None
    with path.open() as file:
        if file.readline().strip() != "[":
            raise ValueError("invalid inspection")
        block = []
        for line in file:
            if line == "]\n" or line == "]":
                break
            block.append(line)
            if line.rstrip() not in ("  },", "  }"):
                continue
            obu = json.loads("".join(block).rstrip().rstrip(","))
            block.clear()
            core = obu.get("frame_header_core", {})
            if pending is not None and core:
                packet, hint = pending
                if (
                    obu.get("ivf_frame") != packet
                    or core.get("frame_type") != "inter"
                    or not core.get("immediate_output_frame")
                    or core.get("implicit_output_frame")
                    or core.get("show_existing_frame")
                    or core.get("order_hint_lsb") != hint
                ):
                    raise ValueError("unresolved hidden key overlay")
                pending = None
            if obu.get("frame_header_prefix", {}).get("is_key_frame"):
                index = obu["ivf_frame"]["pts"]
                if index != immediate + implicit:
                    raise ValueError("key PTS mismatch with counted pictures")
                if not core.get("immediate_output_frame"):
                    hint = core.get("order_hint_lsb")
                    if (
                        core.get("frame_type") != "key"
                        or core.get("implicit_output_frame")
                        or core.get("refresh_frame_flags") != 255
                        or hint is None
                    ):
                        raise ValueError("unresolved key frame display position")
                    pending = obu["ivf_frame"], hint
                    hidden_keys.append(index)
                if not keys or keys[-1] != index:
                    keys.append(index)
            immediate += int(bool(core.get("immediate_output_frame")))
            implicit += int(bool(core.get("implicit_output_frame")))
            if core.get("show_existing_frame"):
                display += 1
            if core.get("frame_type") is not None:
                coded += 1
                hidden += int(not core.get("immediate_output_frame"))
            q = core.get("quantization", {}).get("base_q_idx")
            if q is not None:
                qs.append(q)
    if pending is not None or block or not qs or keys[:1] != [0]:
        raise ValueError("incomplete frame inspection")
    return {
        "keys": keys,
        "hidden_keys": hidden_keys,
        "non_immediate": hidden,
        "immediate": immediate,
        "implicit": implicit,
        "show_existing": display,
        "qmin": min(qs),
        "qmax": max(qs),
        "coded": coded,
        "quantized": len(qs),
        "q1_count": qs.count(1),
    }


def score(root, source, row, tools):
    scorer, oracle, frames = (tool(tools[n]) for n in ("splot", "avmdec", "frame_score"))
    fps, count = Fraction(row["fps"]), row["frames"]
    stream = root / "out.ivf"
    bits, pts = ivf(
        stream,
        count,
        fps,
        (row["width"], row["height"]),
        sequential=row["engine"] == "splot",
        implicit=row["engine"] != "splot",
    )
    receipt = rate_metrics(bits, fps, row["target_kbps"], count)
    receipt.update(ivf_sha256=digest(stream), sequential_pts=all(t == i for i, t in enumerate(pts)))
    write_json(root / "packets.json", {"bits": bits, "pts": pts})

    def execute(name, *cmd):
        return run(list(map(str, cmd)), root, name, tools.get("timeout", 3600))

    execute("validate", scorer, "validate", "--strict", stream)
    execute("inspect", scorer, "inspect", "--json", stream)
    receipt.update(inspect(root / "inspect.stdout"))
    if receipt["immediate"] + receipt["implicit"] != count:
        raise ValueError("frame header display count differs from source")
    (root / "inspect.stdout").unlink()
    decoder = execute(
        "reference",
        oracle,
        "-t",
        "1",
        f"--output-bit-depth={row['depth']}",
        "--framestats=reference.csv",
        "-o",
        "reference.y4m",
        stream,
    )
    reference = root / "reference.y4m"
    actual = y4m(reference, raw=True)
    for k in ("width", "height", "depth", "frames"):
        if actual[k] != row[k]:
            raise ValueError(f"reference decode mismatch for {k}")
    execute(
        "decode",
        scorer,
        "decode",
        stream,
        "--threads",
        "1",
        "--output-format",
        "raw",
        "-o",
        "other.yuv",
    )
    if digest(root / "other.yuv") != actual["raw_sha256"]:
        raise ValueError("reference mismatch")
    (root / "other.yuv").unlink()
    execute("scores", frames, source, reference)
    with (root / "scores.stdout").open() as f:
        scores = list(csv.DictReader(f))
    if (
        len(scores) != count + 1
        or scores[-1]["kind"] != "video"
        or int(scores[-1]["index"]) != count
    ):
        raise ValueError("missing scores")
    receipt.update(temporal([float(q["xpsnr_y"]) for q in scores[:-1]], fps))
    receipt.update(
        add_weighted({k: float(v) for k, v in scores[-1].items() if k not in ("kind", "index")})
    )
    for k, v in list(receipt.items()):
        if isinstance(v, float) and not math.isfinite(v):
            receipt[k] = None
            receipt["saturated"] = True
    if not tools.get("keep_y4m"):
        reference.unlink()
    return dict(
        receipt,
        raw_sha256=actual["raw_sha256"],
        decode_wall_s=decoder["wall_s"],
        decode_cpu_s=decoder["cpu_s"],
        scorer_sha256=digest(scorer),
        avmdec_sha256=digest(oracle),
        frame_score_sha256=digest(frames),
    )


def point(params, folder, tools, mode="full"):
    source = Path(params["source"]).resolve()
    root = Path(folder).resolve()
    if mode == "score":
        old = json.loads((root / "encoded.json").read_text())
        if old.get("ivf_sha256") != digest(root / "out.ivf") or any(
            old[k] != v for k, v in params.items()
        ):
            raise ValueError("different experiment or bitstream")
        verify_input(source, old["input_sha256"])
        data = old
    else:
        verify_input(source, params["input_sha256"])
        data = y4m(source)
        if any(data[k] != params.get(k, data[k]) for k in data):
            raise ValueError("source metadata mismatch")
        root.mkdir(parents=True, exist_ok=False)
        data.update(params, host=platform.platform(), schema=1)
        write_json(root / "requested.json", data)
        data.update(encode(root, source, params, data))
        data["ivf_sha256"] = digest(root / "out.ivf")
        write_json(root / "encoded.json", data)
    if mode != "encode":
        data.update(score(root, source, data, tools))
        write_json(root / "scored.json", data)
    return data


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("manifest", type=Path)
    cli.add_argument("out", type=Path)
    cli.add_argument("--mode", choices=("full", "score", "encode"), default="full")
    args = cli.parse_args()
    plan = json.loads(args.manifest.read_text())
    for name, p in plan["points"].items():
        if not re.fullmatch(r"[a-zA-Z0-9_-]+", name):
            raise ValueError(f"invalid run name {name}")
        row = point(p, args.out / name, plan["tools"], args.mode)
        print(
            name,
            *(row.get(f) for f in ("cpu_s", "wall_s", "actual_kbps", "xpsnr_y", "keys")),
            flush=True,
        )
