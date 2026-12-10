# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Compare equivalent PC-Wiener fixtures across two exact release builds."""

import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
import sys

ROOT = Path.cwd()
sys.path.insert(0, str(ROOT / "scripts"))
from kernel_linux import cpu_info
from kernel_provenance import file_digest
from kernel_stats import order, percentile

spec = importlib.util.spec_from_file_location("kernel_cli", ROOT / "scripts/kernel-suite.py")
cli = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cli)
SUITE = "splot_recon"
WRAPPERS = (
    "recon/pc-wiener-rows/8bit/32x4/word",
    "recon/pc_wiener_filter/8bit/64x64/one-wide-cell",
    "recon/pc_wiener_filter/10bit/64x64/fitting",
)


def build(root):
    suites = {SUITE: cli.SUITES[SUITE]}
    cargo = subprocess.check_output(cli.build_command("release", suites), cwd=root, text=True)
    return Path(cli.executables(cargo, suites)[SUITE])


def build_external(root):
    examples = root / "crates/splot-recon/examples"
    examples.mkdir(exist_ok=True)
    shutil.copyfile(Path(__file__).with_name("audit-wiener-external.rs"),
                    examples / "audit_pc_wiener.rs")
    cargo = subprocess.check_output(
        ["cargo", "build", "--release", "--locked", "-p", "splot-recon",
         "--example", "audit_pc_wiener", "--message-format=json"], cwd=root, text=True,
    )
    target, = [record["executable"] for record in map(json.loads, cargo.splitlines())
               if record["reason"] == "compiler-artifact" and record["target"]["name"] == "audit_pc_wiener"
               and record.get("executable")]
    return Path(target)


def disassemble(binary, destination):
    symbols = subprocess.check_output(["nm", "-S", "--defined-only", binary], text=True)
    destination.with_suffix(".nm.txt").write_text(symbols)
    pattern = re.compile(
        r"kernel_timing_pc_wiener|filter_run_(?:avx2|groups)|pc_wiener_filter_block_padded_with|audit_pc_wiener.*probe"
    )
    ranges = set()
    for line in symbols.splitlines():
        fields = line.split()
        if len(fields) == 4 and fields[2] in ("t", "T") and pattern.search(fields[3]):
            addr, size = (int(value, 16) for value in fields[:2])
            if size:
                ranges.add((addr, addr + size))
    with destination.open("w") as output:
        for start, end in sorted(ranges):
            subprocess.run(["objdump", "-Cd", f"--start-address={start}", f"--stop-address={end}", binary],
                           stdout=output, check=True)
    print(f"{destination.name}: {len(ranges)} matching symbol ranges", flush=True)


def compare_external(binaries, out):
    labels = ("A", "B", "control")
    for depth, fingerprint in ((8, "b3ea4768e931e635"), (10, "cab4d498a34f68f6")):
        def run(label):
            binary = binaries["A" if label == "control" else label]
            row = json.loads(subprocess.check_output([binary, str(depth), "20000"], text=True))
            assert row["input_fingerprint"] == f"fnv1a64:{fingerprint}"
            assert row["calls"] == 20000 and row["depth"] == depth and row["elapsed_ns"] > 0
            return row["elapsed_ns"] / row["calls"]

        warm = {label: run(label) for label in ("A", "B")}
        trials = [{labels[i]: run(labels[i]) for i in order(index, True)} for index in range(12)]
        paired = [100 * (row["B"] / row["A"] - 1) for row in trials]
        control = [100 * (row["control"] / row["A"] - 1) for row in trials]
        result = dict(depth=depth, input_fingerprint=f"fnv1a64:{fingerprint}", calls=20000,
                      warm_ns_per_call=warm, trials_ns_per_call=trials, paired_percent=paired,
                      control_percent=control, paired_median_percent=median(paired),
                      control_absolute_p90_percent=percentile(list(map(abs, control)), 0.9))
        (out / f"external-{depth}.json").write_text(json.dumps(result, indent=2) + "\n")
        print(result, flush=True)


def main():
    base, out = (Path(arg).resolve() for arg in sys.argv[1:])
    out.mkdir()
    binaries = {"A": build(base), "B": build(ROOT)}
    external = {"A": build_external(base), "B": build_external(ROOT)}
    for side, binary in binaries.items():
        disassemble(binary, out / f"{side}.objdump.txt")
    for side, binary in external.items():
        disassemble(binary, out / f"external-{side}.objdump.txt")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    assert os.sched_getaffinity(0) == {cpu}
    models, features = cpu_info({str(cpu)})
    pairs = [(case, case, "A") for case in WRAPPERS]
    pairs.extend([
        ("recon/pc-wiener-rows/8bit/32x4/packed", "recon/pc-wiener-rows/8bit/32x4/word-avx2", "B"),
        ("recon/wiener-ns-luma/8bit/32x4/packed-cells",
         "recon/wiener-ns-luma/8bit/32x4/packed-cells/word-avx2", "B"),
    ])
    manifest = dict(cpu=cpu, cpu_model=models, cpu_features=features, profile="release",
                    strip="none", pairs=pairs,
                    rustc=subprocess.check_output(["rustc", "-vV"], text=True).strip(),
                    binary_sha256={side: file_digest(path) for side, path in binaries.items()},
                    external_sha256={side: file_digest(path) for side, path in external.items()},
                    revisions={side: subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=path,
                                                             text=True).strip()
                               for side, path in {"A": base, "B": ROOT}.items()})
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    failures = []
    for i, (before, after, baseline) in enumerate(pairs, 1):
        command = [sys.executable, "scripts/compare-kernels.py", "--suite", SUITE, "--test", cli.SUITES[SUITE],
                   f"--before-case={before}", f"--after-case={after}",
                   "--before-backend", "avx2", "--after-backend", "avx2", "--pairs", "6",
                   "--repeats", "2", "--control", "--raw-file", str(out / f"{i:02}.jsonl"),
                   "--host-file", str(out / f"{i:02}.host.json"), binaries[baseline], binaries["B"]]
        result = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        (out / f"{i:02}.log").write_text(result.stdout)
        print(result.stdout, end="", flush=True)
        if result.returncode:
            failures.append(i)
    compare_external(external, out)
    if failures:
        raise SystemExit(f"Comparison refused or failed for entries {failures}.")


if __name__ == "__main__":
    main()
