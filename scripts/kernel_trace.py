# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Collect a single-worker GDF histogram and rank disjoint representative row costs."""

import argparse
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

from kernel_records import exact_record
from kernel_revision import (Portable, cache_context, digest, dump, file_digest, git, host_identity, kernel_cache, load, load_report,
                             preflight, resolve)
from kernel_stats import WALL_UNIT


ROOT = Path.cwd()
GUIDE = r"""
Run from the root of the clean Splot checkout being measured. Store reports
outside it. Start with the pinned MountainBike QP135 (8-bit) and ToddlerFountain
QP135 (10-bit) streams. Each supplied file is one complete input window. For a
prefix use a separately hashed file ending at a valid frame boundary. Work on
hidden frames counts toward the cost per output frame.

  python3 scripts/kernel_trace.py collect "$STREAM" --out "$OUT/trace.json" --core-class p --cpu 0
  python3 scripts/kernel_trace.py rank "$OUT/trace.json" > "$OUT/frequencies.json"

Omit both placement options on Apple silicon. Collection checks single-worker
ordinary and instrumented frame hashes, saves a histogram capped at 4,096 bins,
and measures the ordinary release decoder in null mode separately. No samples
from the stream are saved.

Choose a frequent full-width bin from row_bins_by_frequency. A replay suffix is
DEPTH/CLASSES/REF/QP/SCALE/SPAN. Copy the depth, reference table, QP index and
pixel scale. Try uniform, uniform-odd, mixed or mixed-even orientations and a
normalized 10-bit sample span (0..1023, a multiple of four at 8-bit). Change
the orientations or span if the verified target path differs.

  CASE=8/mixed/0/1/4/1020
  python3 scripts/kernel-suite.py compare --suite splot_decode \
    --before-case "gdf/replay/portable/$CASE" --after-case "gdf/replay/target/$CASE" \
    --pairs 6 --repeats 2 --control --core-class p --cpu 0 --out "$OUT/row"
  python3 scripts/kernel_trace.py rank "$OUT/trace.json" "$OUT/row" > "$OUT/ranked.json"

Pass additional comparison directories to rank other cases on the same host.
Each oracle-verified replay must reproduce the measured fingerprint and
implementation. A bin maps once by the target branch, implementation, full
shape, depth, orientations (uniform or mixed), table and scale. Only the target
branch is observed in production. Real inputs in that bin can take different
portable branches from the reconstructed fixture. The fixture
resets a guarded u16 output and uses a hot compact source. Production uses a
tiled source, writes an error row and adds it to the destination separately.
All three trace strides count samples. Coverage includes dropped and narrow
padded calls in the denominator. Overlapping tile timings are ineligible.

Positive savings mean the target was faster. Each term is calls per output
frame times (portable minus target median ns/call). Identical implementations
contribute zero. A mapped case with an inconclusive verdict leaves the aggregate
estimate unset. Individual projections retain their A/A noise and verdict. Ordinary null ns/frame is
an absolute whole-process time. To measure a wall-time change, alternate the
two ordinary release implementations with identical input, placement, window
and thread count and check their frame hashes. Unmeasured stages, cache state
and parallel workers can change how row savings translate to elapsed time.
"""


def clean_revision():
    if not (ROOT / "crates/splot-decode/Cargo.toml").is_file():
        raise ValueError("Run from the root of the Splot revision to build.")
    if git(ROOT, "status", "--porcelain"):
        raise ValueError("Build from a clean committed Splot checkout. Store reports outside it.")
    return resolve(ROOT, "HEAD")


def comparable_build(context):
    config = {key: context[key] for key in ("rustc", "cargo", "profile_settings", "config_sha256", "lock_sha256")}
    config["compiler_environment"] = {key: val for key, val in context["environment"].items()
                                      if key != "CARGO_TARGET_DIR" and key.startswith((
                                          "RUSTC", "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_TARGET_",
                                          "CARGO_BUILD_RUST", "CARGO_BUILD_TARGET", "CC", "CXX", "AR", "LD",
                                          "CFLAGS", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET"))}
    return config


def build_context(revision):
    _, context, _ = cache_context(ROOT, [], revision, None)
    return comparable_build(Portable(ROOT, kernel_cache()).value(context))


def executable(package, *, trace, test=False):
    mode = ["test", "--no-run", "--lib"] if test else ["build", "--bin", "splot"]
    cmd = ["cargo", *mode, "-p", package, "--locked", "--release", "--message-format=json-render-diagnostics"]
    if trace:
        cmd.extend(["--features", "kernel-trace"])
    result = subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, text=True)
    records = [load(line) for line in result.stdout.splitlines()]
    for row in records:
        if row.get("reason") == "compiler-message":
            print(row["message"]["rendered"], end="", file=sys.stderr)
    result.check_returncode()
    name = "splot_decode" if test else "splot"
    paths = [Path(row["executable"]) for row in records if row.get("executable")
             and row["target"]["name"] == name and row["profile"]["test"] == test]
    if len(paths) != 1:
        raise ValueError(f"Expected one Cargo executable for {name}.")
    return paths[0]


def run_host(args):
    uname = os.uname()
    host = {"os": uname.sysname, "release": uname.release, "arch": uname.machine}
    native = preflight(args, ROOT)
    pin = {}
    if sys.platform == "linux":
        from kernel_linux import pin_options
        if (args.cpu is not None or args.core_class) and native["placement"]["status"] != "selected":
            raise ValueError(f"Requested CPU placement failed: {native['placement']}")
        pin = pin_options(native)
    elif args.cpu is not None or args.core_class:
        raise ValueError("Explicit CPU placement requires Linux.")
    platform = "linux" if sys.platform == "linux" else "macos"
    return host_identity({"host": host, "platform": {platform: native}}), pin


def runtime_env():
    return {key: val for key, val in os.environ.items()
            if key not in ("SPLOT_SIMD", "SPLOT_GDF_TRACE") and not key.startswith("SPLOT_KERNEL")}


def collect(args):
    revision = clean_revision()
    host, pin = run_host(args)
    context = build_context(revision)
    stream = args.stream.resolve()
    stream_sha256 = file_digest(stream)
    flags = ["--threads", "1", "--frame-delay", "1"]
    env = runtime_env()
    with tempfile.TemporaryDirectory(prefix="splot-gdf-") as directory:
        ordinary = Path(directory) / "ordinary"
        shutil.copy2(executable("splot-cli", trace=False), ordinary)
        traced = Path(directory) / "instrumented"
        shutil.copy2(executable("splot-cli", trace=True), traced)
        histogram = Path(directory) / "rows.json"

        def decode(binary, options, environment):
            return subprocess.check_output([binary, "decode", *flags, *options, stream], env=environment, **pin)

        hash_options = ["--output-format", "hash", "--json"]
        report = decode(ordinary, hash_options, env)
        if decode(traced, hash_options, {**env, "SPLOT_GDF_TRACE": str(histogram)}) != report:
            raise ValueError("Instrumented and ordinary decode hash reports differ.")
        hash_report = load(report)
        frames = hash_report["frames"]
        if (hash_report["selected_thread_policy"] != "1" or not frames
                or any(f["output_index"] != i or not f["hashes"] for i, f in enumerate(frames))):
            raise ValueError("Decode produced no verified frames.")
        elapsed = []
        null_options = ["--output-format", "null"]
        decode(ordinary, null_options, env)
        for _ in range(args.wall_runs):
            start = time.perf_counter_ns()
            decode(ordinary, null_options, env)
            elapsed.append(time.perf_counter_ns() - start)
        raw = load(histogram.read_bytes())
        bins(raw)
        output = {
            "version": 1, "revision": revision, "host": host, "stream_sha256": stream_sha256,
            "window": {"input": "entire-file", "frames": len(frames)},
            "depths": sorted({f["bit_depth"] for f in frames}), "decode_flags": flags,
            "build_context": context,
            "build_sha256": {"ordinary": file_digest(ordinary), "instrumented": file_digest(traced)},
            "decode_hash_report_sha256": digest(report), "ordinary_null_wall_ns": elapsed, "histogram": raw,
        }
    if clean_revision() != revision or file_digest(stream) != stream_sha256:
        raise ValueError("Source revision or stream changed during collection.")
    with args.out.open("x", encoding="utf-8") as file:
        print(dump(output), file=file)


def nonnegative(value):
    return type(value) is int and value >= 0


def bins(histogram):
    if (type(histogram["version"]) is not int or histogram["version"] != 1
            or not nonnegative(histogram["dropped_calls"]) or not isinstance(histogram["rows"], list)
            or len(histogram["rows"]) > 4096):
        raise ValueError("Invalid GDF histogram version or counts.")
    seen = set()
    for row in histogram["rows"]:
        key = tuple(row[k] for k in ("operation", "bit_depth", "width", "height", "source_stride",
                                     "output_stride", "plane_stride", "classes", "implementation", "path",
                                     "fallback", "ref_dst_idx", "qp_idx", "pix_scale"))
        if (key in seen or row["operation"] != "gdf-sym-rows" or row["bit_depth"] not in (8, 10)
                or not all(type(row[k]) is int for k in ("bit_depth", "width", "height"))
                or row["height"] != 2 or row["width"] not in range(2, 17, 2)
                or type(row["fallback"]) is not bool or row["fallback"] != (row["width"] < 16)
                or row["classes"] not in ("uniform", "mixed")
                or not all(type(row[k]) is str and row[k] for k in ("implementation", "path"))
                or not all(nonnegative(row[k]) for k in ("ref_dst_idx", "qp_idx", "pix_scale"))
                or not all(nonnegative(row[k]) and row[k] > 0
                           for k in ("calls", "source_stride", "output_stride", "plane_stride"))):
            raise ValueError("Invalid or duplicate GDF row histogram bin.")
        seen.add(key)
    return histogram["rows"]


def verify(binary, fixture, pin):
    selector = fixture["selector"]
    env = {**runtime_env(), "SPLOT_KERNEL": selector, "SPLOT_KERNEL_JSON": "1", "SPLOT_KERNEL_EXACT": "1",
           "SPLOT_KERNEL_VERIFY": "1", "SPLOT_SIMD": fixture["requested_policy"]}
    env.setdefault("RUST_MIN_STACK", "16777216")
    proc = subprocess.run([binary, fixture["test"], "--exact", "--ignored", "--nocapture", "--test-threads=1"],
                          env=env, capture_output=True, text=True, **pin)
    if proc.returncode:
        raise ValueError(f"Replay failed for {selector}.\n{proc.stderr}\n{proc.stdout}")
    row = exact_record(proc.stdout, selector, fixture["suite"], fixture["test"])
    if row["mode"] != "verify" or any(row[k] != v for k, v in fixture.items()):
        raise ValueError(f"Replay workload differs from measured fixture {selector}.")
    attest = [line.split("\t")[1:] for line in proc.stderr.splitlines() if line.startswith("SPLOT_GDF_REPLAY\t")]
    identity = [selector, fixture["implementation"], fixture["input_fingerprint"]]
    if len(attest) != 1 or len(attest[0]) != 4 or attest[0][:3] != identity or not attest[0][-1]:
        raise ValueError(f"Missing or mismatched replay path for {selector}.")
    return attest[0][-1]


def measured_case(path, trace, binary, pin):
    meta, rows = load_report(path)
    if (meta["status"] != "complete" or meta["legacy"] or len(rows) != 1 or rows[0]["unit"] != WALL_UNIT
            or host_identity(meta) != trace["host"]
            or comparable_build(meta["builds"]["before"]) != trace["build_context"] or any(
                build["revision"] != trace["revision"] or build["working_tree_sha256"] is not None
                for build in meta["builds"].values())):
        raise ValueError(f"{path}: expected one wall comparison at the same host, placement and clean release build.")
    before, after = (meta["workloads"][side] for side in ("before", "after"))
    d = after["descriptor"]
    if (d.get("operation") != "gdf-sym-rows" or d.get("shape") != [16, 2] or d.get("blocks_per_call") != 1
            or before["suite"] != "splot_decode" or after["suite"] != "splot_decode"
            or before["resolved_backend"] != after["resolved_backend"]
            or not before["selector"].startswith(("gdf/portable/", "gdf/replay/portable/"))
            or not after["selector"].startswith(("gdf/target/", "gdf/replay/target/"))):
        raise ValueError(f"{path}: expected one portable-to-target GDF row comparison.")
    paths = [verify(binary, side, pin) for side in (before, after)]
    row = rows[0]
    return {
        "case": row["case"], "descriptor": d, "input_fingerprint": after["input_fingerprint"],
        "portable_selector": before["selector"], "target_selector": after["selector"],
        "portable_implementation": before["implementation"], "target_implementation": after["implementation"],
        "portable_path": paths[0], "target_path": paths[1], "raw_sha256": meta["raw_sha256"],
        "verdict": row["verdict"], "reason": row["reason"], "aa_noise_pct": row["aa_noise_pct"],
        "before_ns_call": row["before"], "after_ns_call": row["after"],
    }


def rank(trace, cases):
    if type(trace["version"]) is not int or trace["version"] != 1:
        raise ValueError("Unsupported trace record version.")
    frames = trace["window"]["frames"]
    wall = trace["ordinary_null_wall_ns"]
    if not nonnegative(frames) or not frames or not wall or any(not nonnegative(n) or not n for n in wall):
        raise ValueError("Invalid output window or ordinary release timing.")
    histogram = trace["histogram"]
    rows = bins(histogram)
    unmapped = {"dropped": histogram["dropped_calls"], "narrow_fallback": 0, "no_verified_fixture": 0}
    keyed = {}
    fields = ("bit_depth", "classes", "ref_dst_idx", "qp_idx", "pix_scale")
    for case in cases:
        key = (case["target_implementation"], case["target_path"], *(case["descriptor"][k] for k in fields))
        if key in keyed:
            raise ValueError(f"Ambiguous replay for {key}. Select one report per measured case.")
        keyed[key] = {**case, "calls": 0}
    assignments = []
    for row in sorted(rows, key=lambda row: -row["calls"]):
        key = (row["implementation"], row["path"], *(row[k] for k in fields))
        match = keyed.get(key)
        if row["fallback"]:
            unmapped["narrow_fallback"] += row["calls"]
            match = None
        elif match is None:
            unmapped["no_verified_fixture"] += row["calls"]
        else:
            match["calls"] += row["calls"]
        assignments.append({**row, "matched_case": match["case"] if match else None})
    cases = list(keyed.values())
    for case in cases:
        saving = case["before_ns_call"] - case["after_ns_call"]
        if case["verdict"] == "control":
            saving = 0
        case["estimated_saving_ns_frame"] = saving * case["calls"] / frames
    mapped = sum(c["calls"] for c in cases)
    inconclusive = sum(c["calls"] for c in cases if c["verdict"] == "inconclusive")
    total = mapped + sum(unmapped.values())
    return {
        "revision": trace["revision"], "host": trace["host"], "stream_sha256": trace["stream_sha256"],
        "window": trace["window"], "trace_version": histogram["version"],
        "total_row_calls": total, "mapped_calls": mapped,
        "mapped_fraction": mapped / total if total else None, "unmapped_calls": unmapped,
        "inconclusive_mapped_calls": inconclusive,
        "estimated_saving_ns_frame": (sum(c["estimated_saving_ns_frame"] for c in cases)
                                      if mapped and not inconclusive else None),
        "ordinary_null_wall_ns_frame": statistics.median(wall) / frames,
        "row_bins_by_frequency": assignments,
        "ranking": sorted(cases, key=lambda c: (-c["estimated_saving_ns_frame"], c["case"])),
    }


def positive(text):
    number = int(text)
    if number < 1:
        raise argparse.ArgumentTypeError("must be positive")
    return number


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=GUIDE,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    modes = parser.add_subparsers(dest="mode", required=True)
    collect_args = modes.add_parser("collect", help="build, compare decode hashes and measure ordinary release")
    collect_args.add_argument("stream", type=Path)
    collect_args.add_argument("--out", type=Path, required=True)
    collect_args.add_argument("--wall-runs", default=3, type=positive)
    collect_args.add_argument("--core-class", choices=("p", "e"))
    collect_args.add_argument("--cpu", type=int)
    rank_args = modes.add_parser("rank", help="replay measured fixtures and rank their representative savings")
    rank_args.add_argument("trace", type=Path)
    rank_args.add_argument("reports", type=Path, nargs="*")
    args = parser.parse_args()
    if args.mode == "collect":
        collect(args)
        return
    trace = load(args.trace.read_bytes())
    cases = []
    if args.reports:
        if clean_revision() != trace["revision"] or build_context(trace["revision"]) != trace["build_context"]:
            raise ValueError("Replay in a clean checkout at the trace revision.")
        linux = trace["host"]["linux"] or {}
        placement = linux.get("placement", {})
        args.core_class = placement.get("core_class")
        args.cpu = placement.get("requested_cpu")
        host, pin = run_host(args)
        if host != trace["host"]:
            raise ValueError("Replay requires the recorded host and placement.")
        binary = executable("splot-decode", trace=True, test=True)
        cases = [measured_case(path, trace, binary, pin) for path in args.reports]
    print(json.dumps(rank(trace, cases), indent=2, allow_nan=False))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
