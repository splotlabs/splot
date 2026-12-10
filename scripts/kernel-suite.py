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

from kernel_records import records as kernel_records
from kernel_selection import select_rows, selection, text_row


SUITES = {
    "splot_core": "kernel_timing_",
    "splot_decode": "kernel_timing_",
    "splot_encode": "encoder_kernel_timings",
    "splot_recon": "kernel_timing_",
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


def test_output(binary, target, test, env, root, exact_test):
    cmd = [binary, test, "--ignored", "--nocapture", "--test-threads=1"]
    if exact_test:
        cmd.append("--exact")
    result = subprocess.run(cmd, cwd=root, env=env, text=True, stdout=subprocess.PIPE)
    if result.returncode:
        raise SystemExit(result.stdout or f"{binary} exited with status {result.returncode}")
    if re.search(r"^running 0 tests$", result.stdout, re.MULTILINE):
        raise SystemExit(f"{target}: no ignored tests matched {test!r}")
    return result.stdout


def run_suite(binary, target, test, env, root, *, exact_test=False):
    stdout = test_output(binary, target, test, env, root, exact_test)
    rows = kernel_records(stdout, suite=target, test=test if exact_test else None)
    if env.get("SPLOT_KERNEL_EXACT") and any(row["selector"] != env["SPLOT_KERNEL"] for row in rows):
        raise SystemExit(f"{target}: a kernel record did not match the exact selector")
    return rows


def build_command(profile, suites):
    command = ["cargo", "test", "--no-run", "--locked", "--profile", profile,
               "--message-format=json-render-diagnostics"]
    libraries = [name.replace("_", "-") for name in suites if name.startswith("splot_")]
    integrations = [name for name in suites if not name.startswith("splot_")]
    for crate in sorted(set(libraries + (["splot-recon"] if integrations else []))):
        command.extend(["-p", crate])
    if libraries:
        command.append("--lib")
    for target in integrations:
        command.extend(["--test", target])
    return command


def main():
    root = Path(__file__).resolve().parents[1]
    if len(sys.argv) > 1 and sys.argv[1] in ("compare", "report", "preflight"):
        import kernel_revision

        return kernel_revision.main(root, SUITES, build_command, executables, sys.argv[1:])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("list", "smoke", "screen", "time", "verify"))
    parser.add_argument("--suite", choices=SUITES, help="build and run only this suite")
    parser.add_argument("--case", default="", help="select case labels containing this text")
    parser.add_argument("--profile", default="release", help="Cargo profile when building the suites")
    parser.add_argument("--binaries", action="store_true", help="also print the executable paths")
    parser.add_argument("--json", action="store_true", help="print one JSON record per case")
    parser.add_argument("--exact", action="store_true", help="match the complete case selector")
    parser.add_argument("--selection", choices=("quick", "wider"), help="run a named fixture selection")
    args = parser.parse_args()
    if args.selection and (args.case or args.exact):
        parser.error("--selection cannot be used with --case or --exact")
    if args.exact and not args.case:
        parser.error("--exact requires --case")
    if args.mode == "verify" and not (args.exact or args.selection):
        parser.error("verify requires --selection or an exact case")
    selected = selection(root, args.selection, SUITES, args.suite) if args.selection else []
    targets = {case.suite for case in selected} or ({args.suite} if args.suite else SUITES.keys())
    suites = {name: test for name, test in SUITES.items() if name in targets}
    command = build_command(args.profile, suites)
    records = subprocess.check_output(command, cwd=root, text=True)
    binaries = executables(records, suites)
    env = {**os.environ, "SPLOT_KERNEL": args.case}
    for key in ("SPLOT_KERNEL_LIST", "SPLOT_KERNEL_SMOKE", "SPLOT_KERNEL_SCREEN", "SPLOT_KERNEL_CALLS",
                "SPLOT_KERNEL_JSON", "SPLOT_KERNEL_VERIFY", "SPLOT_KERNEL_EXACT"):
        env.pop(key, None)
    env.setdefault("RUST_MIN_STACK", "16777216")
    if selected:
        if args.binaries:
            for target, binary in binaries.items():
                print(f"{target}\t{binary}", file=sys.stderr)

        def read_selected_case(case, mode):
            exact_env = {
                **env,
                "SPLOT_KERNEL_JSON": "1",
                "SPLOT_KERNEL_EXACT": "1",
                "SPLOT_KERNEL": case.selector,
            }
            if mode != "time":
                exact_env["SPLOT_KERNEL_" + mode.upper()] = "1"
            return run_suite(binaries[case.suite], case.suite, case.test, exact_env, root, exact_test=True)

        for row in select_rows(selected, args.mode, read_selected_case):
            print(json.dumps(row) if args.json else text_row(row), flush=True)
        return
    if args.json or args.mode == "verify":
        env["SPLOT_KERNEL_JSON"] = "1"
    if args.exact:
        env["SPLOT_KERNEL_EXACT"] = "1"
    if args.mode in ("list", "smoke", "screen", "verify"):
        env["SPLOT_KERNEL_" + args.mode.upper()] = "1"
    labels = set()
    for target, test in suites.items():
        binary = binaries[target]
        if args.binaries:
            print(f"{target}\t{binary}", file=sys.stderr)
        if args.json or args.mode == "verify":
            rows = run_suite(binary, target, test, env, root)
            if any(row["mode"] != args.mode for row in rows):
                raise SystemExit(f"{target}: a kernel record did not match mode {args.mode!r}")
            cases = ((row["selector"], json.dumps(row) if args.json
                      else f"{target}\t{row['selector']}\tparity passed") for row in rows)
        else:
            stdout = test_output(binary, target, test, env, root, False)
            matches = re.findall(r"(\S+)\t(kernel case|smoke passed|[0-9.]+ ns/call[^\n]*)", stdout)
            cases = ((selector, f"{target}\t{selector}\t{value}") for selector, value in matches)
        previous_count = len(labels)
        for selector, output in cases:
            if selector in labels:
                raise SystemExit(f"Duplicate kernel label: {selector}")
            labels.add(selector)
            print(output, flush=True)
        if not args.case and len(labels) == previous_count:
            raise SystemExit(f"{target}: no kernel labels reported")
    if not labels:
        raise SystemExit(f"No kernel labels matched {args.case!r}")


if __name__ == "__main__":
    sys.exit(main())
