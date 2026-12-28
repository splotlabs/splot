# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Reduce the driver CSV against the archived IVF records and launch envelope."""

import csv
import itertools
import re
from fractions import Fraction
from statistics import median

from fronts import diagnostic, positive
from frozen import measure
from instrument import CAP

NS = 1_000_000_000
SIMD = {"scalar", "fallback", "sse2", "avx2", "avx512", "neon"}
IDENTITY = ("input_sha256", "exe_sha256", "ivf_sha256", "frames", "packets", "threads", "passes")
TIMES = (
    "first_packet_s",
    "p99_packet_interval_s",
    "drain_s",
    "pass1_wall_s",
    "pass2_wall_s",
    "pass1_cpu_s",
    "pass2_cpu_s",
    "analysis_s",
    "rewind_and_setup_s",
    "split_probe_s",
    "flush_to_eos_s",
    "finish_writer_s",
    "publication_s",
    "launch_to_driver_s",
    "encode_to_first_packet_s",
    "process_wall_s",
    "process_cpu_s",
    "launch_uncertainty_s",
    "clock_drift_s",
)


def cpu(value, ticks):
    if value == "unavailable":
        return None, None
    if re.fullmatch(r"ticks=\d+", value) and ticks > 0:
        return int(value[6:]) / ticks, 1 / ticks
    ps = re.fullmatch(r"ps=(?:(\d+)-)?(?:(\d+):)?(\d+):([0-5]\d)(?:\.(\d+))?", value)
    if ps:
        days, hours, minutes, seconds, frac = ps.groups(default="0")
        whole = ((int(days) * 24 + int(hours)) * 60 + int(minutes)) * 60 + int(seconds)
        scale = 10 ** len(frac) if "." in value else 1
        return whole + int(frac) / scale, 1 / scale
    raise ValueError(f"unrecognized CPU observation {value!r}")


def number(value):
    if not re.fullmatch(r"[0-9]{1,20}", value):
        raise ValueError(f"malformed trace integer {value!r}")
    return int(value)


def parse(trace, score, stream):
    frames = score["frames"]
    if not 0 < frames <= CAP or trace.stat().st_size > 256 * (frames + 10):
        raise ValueError("outside diagnostic event budget")
    bits, pts = measure.ivf(
        stream, frames, Fraction(score["fps"]), (score["width"], score["height"])
    )
    if score["packets"] != len(bits):
        raise ValueError("packet count mismatch")
    with trace.open(newline="") as file:
        reader = csv.reader(file, strict=True)
        if next(reader, None) != ["event", "at_ns", "value", "pts", "bytes"]:
            raise ValueError("malformed trace header")
        markers = {}
        values = {}

        def marker(name, has_value=False):
            row = next(reader, [])
            if len(row) != 5 or row[0] != name or any(row[3:]) or bool(row[2]) != has_value:
                raise ValueError(f"expected {name} trace event")
            markers[name], values[name] = number(row[1]), row[2]

        marker("start", True)
        if score["passes"] == 2:
            marker("analysis", True)
            marker("split", True)
            marker("resume")
            if number(values["analysis"]) != frames:
                raise ValueError("first-pass count mismatch")
        times = []
        for i, size in enumerate(bits):
            row = next(reader, [])
            if (
                len(row) != 5
                or row[0] != "packet"
                or row[2]
                or (number(row[3]), number(row[4])) != (pts[i], size // 8)
            ):
                raise ValueError(f"packet {i} differs from scored IVF")
            times.append(number(row[1]))
        marker("flush", True)
        marker("drained")
        marker("writer")
        marker("publish", True)
        marker("cpu", True)
        marker("backend", True)
        if next(reader, None) is not None:
            raise ValueError("trailing trace events")
    if (
        markers["start"] != 0
        or list(markers.values()) != sorted(markers.values())
        or markers["cpu"] != markers["publish"]
        or markers["backend"] != markers["publish"]
        or markers.get("resume", 0) >= min(times[0], markers["flush"])
        or markers["drained"] < times[-1]
        or markers["publish"] <= markers["flush"]
        or any(b <= a for a, b in itertools.pairwise(times))
        or number(values["flush"]) != frames
        or values["backend"] not in SIMD
    ):
        raise ValueError("invalid event order, timestamps, display count or SIMD backend")
    return markers, values, times


def reduce_trace(trace, score, stream, clock, process):
    marks, values, packets = parse(trace, score, stream)
    if not all(positive(process[k]) for k in ("wall_s", "cpu_s")) or process["exit"] != 0:
        raise ValueError("failed or invalid trace process")
    started, ended = number(values["start"]), number(values["publish"])
    launch = started - clock["epoch_ns"]
    elapsed = clock["elapsed_ns"]
    uncertainty = elapsed / NS - process["wall_s"]
    drift = max(
        abs(ended - started - marks["publish"]),
        abs(clock["end_epoch_ns"] - clock["epoch_ns"] - elapsed),
    )
    if (
        launch < 0
        or ended > clock["end_epoch_ns"]
        or uncertainty < 0
        or marks["publish"] > process["wall_s"] * NS
        or drift > max(1_000_000, elapsed / 10_000)
    ):
        raise ValueError("inconsistent launch clock or time outside process envelope")
    split = marks.get("split", -launch)
    result = {
        "runtime_simd": values["backend"],
        "launch_to_driver_s": launch / NS,
        "launch_uncertainty_s": uncertainty,
        "clock_drift_s": drift / NS,
        "first_packet_s": (launch + packets[0]) / NS,
        "encode_to_first_packet_s": (packets[0] - split) / NS,
        "flush_to_eos_s": (marks["drained"] - marks["flush"]) / NS,
        "finish_writer_s": (marks["writer"] - marks["drained"]) / NS,
        "publication_s": (marks["publish"] - marks["writer"]) / NS,
        "drain_s": (marks["publish"] - marks["flush"]) / NS,
        "pass1_wall_s": (launch + split) / NS,
        "pass2_wall_s": (marks["publish"] - split) / NS,
        "process_wall_s": process["wall_s"],
        "process_cpu_s": process["cpu_s"],
        "measurement_gaps": [],
    }
    if len(packets) > 1:
        intervals = [b - a for a, b in itertools.pairwise(packets)]
        result["p99_packet_interval_s"] = measure.percent_order(intervals, 0.99) / NS
    if uncertainty > result["first_packet_s"] * 0.03:
        result["measurement_gaps"].append("launch uncertainty exceeds 3% of first packet")
    ticks = clock["ticks_per_s"]
    end_cpu, unit = cpu(values["cpu"], ticks)
    if "analysis" in marks:
        start_cpu, first_unit = cpu(values["split"], ticks)
        result["analysis_s"] = (launch + marks["analysis"]) / NS
        result["rewind_and_setup_s"] = (split - marks["analysis"]) / NS
        result["split_probe_s"] = (marks["resume"] - split) / NS
        if result["split_probe_s"] > result["pass2_wall_s"] * 0.03:
            result["measurement_gaps"].append("CPU sampling exceeds 3% of pass 2")
        if first_unit and unit and first_unit != unit:
            raise ValueError("inconsistent CPU sample resolution")
        if start_cpu:
            result["pass1_cpu_s"] = start_cpu
    else:
        start_cpu = result["pass1_cpu_s"] = 0
    if end_cpu is not None:
        if end_cpu > process["cpu_s"] + 2 * unit:
            raise ValueError("CPU observation exceeds process total")
        result["cpu_resolution_s"] = unit
        if start_cpu is not None:
            if end_cpu < start_cpu:
                raise ValueError("regressing CPU observations")
            if end_cpu > start_cpu:
                result["pass2_cpu_s"] = end_cpu - start_cpu
    for field in ("pass1_cpu_s", "pass2_cpu_s"):
        if unit and result.get(field) and 2 * unit > result[field] * 0.03:
            result["measurement_gaps"].append(f"coarse CPU resolution for {field}")
    return result


def summarize(score, observations):
    if len(observations) != 4:
        raise ValueError("expected one warm-up and three diagnostic trials")
    if len({r["runtime_simd"] for r in observations}) != 1:
        raise ValueError("unstable SIMD selection")
    result = {k: score[k] for k in IDENTITY}
    result.update(
        latency_source="encoder-events",
        runtime_simd=observations[0]["runtime_simd"],
        measurement_gaps=sorted({g for r in observations for g in r["measurement_gaps"]}),
        relative_spread={},
    )
    for k in TIMES + ("cpu_resolution_s",):
        values = [r[k] for r in observations[1:] if k in r]
        if len(values) != 3:
            continue
        result[k] = median(values)
        if k in TIMES[:7] and result[k]:
            noise = max(abs(v / result[k] - 1) for v in values)
            result["relative_spread"][k] = noise
            if noise > 0.03 + 1e-12:
                result["measurement_gaps"].append(f"diagnostic spread exceeds 3% for {k}")
    diagnostic(score, result)
    return result
