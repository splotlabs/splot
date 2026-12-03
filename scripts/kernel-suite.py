# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""List or run the codec's isolated kernel fixtures using Cargo's actual test executables."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys


SUITES = {
    "splot_core": "kernel_timing_",
    "splot_decode": "kernel_timing_",
    "splot_encode": "encoder_kernel_timings",
    "splot_recon": "measure_grain_kernels",
    "recon_filter_kernels": "reconstruction_filters",
    "motion_transform_kernels": "",
}


def executables(records, suites):
    found = {}
    for line in records.splitlines():
        record = json.loads(line)
        if record.get("reason") == "compiler-message":
            print(record["message"]["rendered"], file=sys.stderr, end="")
        if record.get("reason") != "compiler-artifact" or not record.get("executable"):
            continue
        name = record["target"]["name"]
        if record["profile"]["test"] and name in suites:
            found[name] = record["executable"]
    missing = suites.keys() - found.keys()
    if missing:
        raise SystemExit(f"Missing test executables: {', '.join(sorted(missing))}")
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("list", "smoke", "screen", "time"))
    parser.add_argument("--suite", choices=SUITES, help="build and run only this suite")
    parser.add_argument("--case", default="", help="select case labels containing this text")
    parser.add_argument("--profile", default="release", help="Cargo profile when building the suites")
    parser.add_argument("--artifacts", type=Path, help="reuse JSON output from cargo test --no-run")
    parser.add_argument("--binaries", action="store_true", help="also print the executable paths")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    suites = {args.suite: SUITES[args.suite]} if args.suite else SUITES
    if args.artifacts:
        records = args.artifacts.read_text()
    else:
        command = ["cargo", "test", "--no-run", "--locked", "--profile", args.profile,
                   "--message-format=json-render-diagnostics"]
        libraries = [name.replace("_", "-") for name in suites if name.startswith("splot_")]
        integrations = [name for name in suites if not name.startswith("splot_")]
        for crate in sorted(set(libraries + (["splot-recon"] if integrations else []))):
            command.extend(["-p", crate])
        if libraries:
            command.append("--lib")
        for target in integrations:
            command.extend(["--test", target])
        records = subprocess.check_output(command, cwd=root, text=True)
    binaries = executables(records, suites)
    env = {**os.environ, "SPLOT_KERNEL": args.case}
    for key in ("SPLOT_KERNEL_LIST", "SPLOT_KERNEL_SMOKE", "SPLOT_KERNEL_SCREEN", "SPLOT_KERNEL_CALLS"):
        env.pop(key, None)
    if args.mode in ("list", "smoke", "screen"):
        env["SPLOT_KERNEL_" + args.mode.upper()] = "1"
    env.setdefault("RUST_MIN_STACK", "16777216")
    labels = set()
    for target, test in suites.items():
        binary = binaries[target]
        if args.binaries:
            print(f"{target}\t{binary}", file=sys.stderr)
        cmd = [binary, test, "--ignored", "--nocapture", "--test-threads=1"]
        result = subprocess.run(cmd, cwd=root, env=env, text=True, stdout=subprocess.PIPE)
        if result.returncode:
            raise SystemExit(result.stdout or f"{binary} exited with status {result.returncode}")
        if re.search(r"^running 0 tests$", result.stdout, re.MULTILINE):
            raise SystemExit(f"{target}: no ignored tests matched {test!r}")
        previous_count = len(labels)
        for match in re.finditer(r"(\S+)\t(kernel case|smoke passed|[0-9.]+ ns/call[^\n]*)", result.stdout):
            label, value = match.groups()
            if label in labels:
                raise SystemExit(f"Duplicate kernel label: {label}")
            labels.add(label)
            print(f"{target}\t{label}\t{value}", flush=True)
        if not args.case and len(labels) == previous_count:
            raise SystemExit(f"{target}: no kernel labels reported")
    if not labels:
        raise SystemExit(f"No kernel labels matched {args.case!r}")


if __name__ == "__main__":
    main()
