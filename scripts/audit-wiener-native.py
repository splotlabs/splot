# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Compare equivalent PC-Wiener fixtures across two exact release builds."""

import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path.cwd()
sys.path.insert(0, str(ROOT / "scripts"))
from kernel_linux import cpu_info
from kernel_provenance import file_digest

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


def disassemble(binary, destination):
    symbols = subprocess.check_output(["nm", "--defined-only", binary], text=True)
    pattern = re.compile(r"kernel_timing_pc_wiener|filter_run_avx2|pc_wiener_filter_block_padded_with")
    names = {line.split()[-1] for line in symbols.splitlines() if pattern.search(line)}
    with destination.open("w") as output:
        for name in sorted(names):
            subprocess.run(["objdump", "-Cd", f"--disassemble={name}", binary],
                           stdout=output, check=True)
    print(f"{destination.name}: {len(names)} matching symbols", flush=True)


def main():
    base, out = (Path(arg).resolve() for arg in sys.argv[1:])
    out.mkdir()
    binaries = {"A": build(base), "B": build(ROOT)}
    for side, binary in binaries.items():
        disassemble(binary, out / f"{side}.objdump.txt")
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
                    binary_sha256={side: file_digest(path) for side, path in binaries.items()},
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
    if failures:
        raise SystemExit(f"Comparison refused or failed for entries {failures}.")


if __name__ == "__main__":
    main()
