# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Compare the encoder SAD-row production trial with its exact base."""

import json
import os
from pathlib import Path
import resource
from statistics import median
import subprocess
import sys
import time

ROOT = Path.cwd()
sys.path.insert(0, str(ROOT / "scripts"))
from kernel_linux import cpu_info, activity_end, activity_start
from kernel_provenance import file_digest
from kernel_stats import order, percentile

EXPECTED_INPUT = {
    8: "29134b7bccc869c4831b979d3481f991b4c520fdbdcd14eef6e3f0931dab487d",
    10: "9c92503229ac64f7f56e2297dbd1cb475cb549c9f8db97a1852f7a0bb8befd14",
}


def build(root):
    subprocess.run(["cargo", "build", "--release", "--locked", "-p", "splot-cli"],
                   cwd=root, check=True)
    return root / "target/release/splot"


def json_file(path, record):
    path.write_text(json.dumps(record, indent=2) + "\n")


def child_cpu_ns():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return round((usage.ru_utime + usage.ru_stime) * 1e9)


def measure(out, clip, depth, binaries):
    output = out.parent / f"search-{depth}.ivf"
    expected = None

    def run(label, index):
        nonlocal expected
        binary = binaries["A" if label == "control" else label]
        command = [binary, "encode", "--preset", "7", "--qp", "140",
                   "--threads", "1", "--limit", "5", clip, "-o", output]
        with (out / f"{depth}.{index}.{label}.log").open("w") as log:
            cpu = child_cpu_ns()
            started = time.perf_counter_ns()
            subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=True)
            wall_ns = time.perf_counter_ns() - started
            cpu_ns = child_cpu_ns() - cpu
        with output.open("rb") as ivf:
            assert ivf.read(4) == b"DKIF", "The encoder did not produce IVF."
        digest = file_digest(output)
        if expected is None:
            expected = digest
        elif digest != expected:
            raise SystemExit(f"The {depth}-bit IVF differs for {index} / {label}.")
        return dict(wall_ns=wall_ns, cpu_ns=cpu_ns, ivf_sha256=digest, ivf_bytes=output.stat().st_size)

    warm = {label: run(label, "warm") for label in ("A", "B")}
    print(f"{depth}-bit initial encodes: {warm}", flush=True)
    labels = ("A", "B", "control")
    trials = []
    with (out / f"{depth}-bit-rounds.jsonl").open("w") as evidence:
        for index in range(6):
            trial = {labels[i]: run(labels[i], index + 1) for i in order(index, True)}
            trials.append(trial)
            print(json.dumps(trial), file=evidence, flush=True)
    deltas = {}
    for metric in ("wall_ns", "cpu_ns"):
        paired = [100 * (run["B"][metric] / run["A"][metric] - 1) for run in trials]
        control = [100 * (run["control"][metric] / run["A"][metric] - 1) for run in trials]
        deltas[metric] = dict(paired_percent=paired, control_percent=control,
                              paired_median_percent=median(paired),
                              control_absolute_p90_percent=percentile(list(map(abs, control)), 0.9))
    result = dict(depth=depth, input_sha256=EXPECTED_INPUT[depth], identical_ivf_sha256=expected,
                  warm=warm, trials=trials, deltas=deltas)
    json_file(out / f"{depth}-bit.json", result)
    print(result, flush=True)


def main():
    base, out = (Path(arg).resolve() for arg in sys.argv[1:])
    out.mkdir()
    binaries = {"A": build(base), "B": build(ROOT)}
    clips = {}
    for depth, digest in EXPECTED_INPUT.items():
        clip = out.parent / f"search-{depth}.y4m"
        subprocess.run([sys.executable, Path(__file__).with_name("generate-search-input.py"),
                        str(depth), clip], check=True)
        assert file_digest(clip) == digest, f"Input digest differs at {depth} bits."
        clips[depth] = clip
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    assert os.sched_getaffinity(0) == {cpu}
    models, features = cpu_info({str(cpu)})
    provenance = dict(
        revisions={label: subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=path,
                                                  text=True).strip()
                   for label, path in {"A": base, "B": ROOT}.items()},
        binary_sha256={label: file_digest(path) for label, path in binaries.items()},
        profile="release", cpu=cpu, cpu_model=models, cpu_features=features,
        command="splot encode --preset 7 --qp 140 --threads 1 --limit 5 INPUT -o OUTPUT",
        width=1280, height=720, frames=5, threads=1,
        rustc=subprocess.check_output(["rustc", "-vV"], text=True).strip(),
    )
    json_file(out / "manifest.json", provenance)
    host = {"placement": {}, "allowed_cpus": [cpu]}
    activity = activity_start(host)
    try:
        for depth, clip in clips.items():
            measure(out, clip, depth, binaries)
    finally:
        json_file(out / "activity.json", activity_end(host, activity))


if __name__ == "__main__":
    main()
