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
from kernel_selection import (
    Case, alternative_groups, moved_suite, require_same_identity, resolve_exact,
    select_rows, selection, text_alternatives, text_row,
)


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


def run_suite(binary, target, test, env, root, mode, *, exact_test=False):
    cmd = [binary, test, "--ignored", "--nocapture", "--test-threads=1"]
    if exact_test:
        cmd.append("--exact")
    if mode != "time":
        env = {**env, "SPLOT_KERNEL_" + mode.upper(): "1"}
    result = subprocess.run(cmd, cwd=root, env=env, text=True, stdout=subprocess.PIPE)
    if result.returncode:
        raise SystemExit(result.stdout or f"{binary} exited with status {result.returncode}")
    if re.search(r"^running 0 tests$", result.stdout, re.MULTILINE):
        raise SystemExit(f"{target}: no ignored tests matched {test!r}")
    rows = kernel_records(result.stdout, suite=target, test=test if exact_test else None)
    if env.get("SPLOT_KERNEL_EXACT") and any(row["selector"] != env["SPLOT_KERNEL"] for row in rows):
        raise SystemExit(f"{target}: a kernel record did not match the exact selector")
    if any(row["mode"] != mode for row in rows):
        raise SystemExit(f"{target}: a kernel record did not match mode {mode!r}")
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

        return kernel_revision.main(root, SUITES, build_command, executables, sys.argv[1:], run_suite)
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="Use compare for paired measurements, report to read saved results, or preflight to check the host. "
               "Use --help after a command to see its options.",
    )
    parser.add_argument("mode", choices=("list", "smoke", "screen", "time", "verify"))
    parser.add_argument("--suite", choices=SUITES, help="build and run only this suite")
    parser.add_argument("--case", default="", help="select case labels containing this text")
    parser.add_argument("--profile", default="release", help="Cargo profile when building the suites")
    parser.add_argument("--binaries", action="store_true", help="also print the executable paths")
    parser.add_argument("--json", action="store_true", help="print one JSON record per case")
    parser.add_argument("--exact", action="store_true", help="match the complete case selector")
    parser.add_argument("--selection", choices=("quick", "wider"), help="run a named fixture selection")
    parser.add_argument("--alternatives", action="store_true", help="group comparable implementations in list output")
    catalogs = parser.add_mutually_exclusive_group()
    catalogs.add_argument("--snapshot", action="store_true", help="export discovery with native build provenance")
    catalogs.add_argument("--catalog", type=Path, action="append", help="list saved snapshots offline; repeat to join")
    args = parser.parse_args()
    if args.alternatives and (args.mode != "list" or args.selection):
        parser.error("--alternatives requires list without --selection")
    if args.selection and (args.case or args.exact):
        parser.error("--selection cannot be used with --case or --exact")
    if args.exact and not args.case:
        parser.error("--exact requires --case")
    if args.snapshot or args.catalog:
        if args.mode != "list" or args.selection or args.binaries or (args.snapshot and args.alternatives):
            parser.error("Use --snapshot and --catalog only with list. Use --alternatives with --catalog.")

    def show_alternatives(rows):
        for group in alternative_groups(rows, args.case, args.exact):
            print(json.dumps(group) if args.json else text_alternatives(group), flush=True)

    def matches(row):
        return (not args.suite or row["suite"] == args.suite) and (
            row["selector"] == args.case if args.exact else args.case in row["selector"]
        )

    if args.catalog:
        from kernel_catalog import read_catalogs, text_producer

        try:
            rows = list(read_catalogs(args.catalog, SUITES))
        except ValueError as error:
            raise SystemExit(str(error)) from error
        if args.alternatives:
            show_alternatives(row for row in rows if not args.suite or row["suite"] == args.suite)
        else:
            for row in filter(matches, rows):
                source = row.pop("producer")
                print(json.dumps({"producer": source, "case": row}) if args.json
                      else f"{text_row(row)}\t{text_producer(source)}")
        return
    if args.snapshot:
        from kernel_catalog import producer, snapshot

        try:
            source = producer(root, args.profile)
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            raise SystemExit(str(error)) from error

    selected = selection(root, args.selection, SUITES, args.suite) if args.selection else []
    targets = {case.suite for case in selected} or ({args.suite} if args.suite else SUITES.keys())
    suites = {name: test for name, test in SUITES.items() if name in targets}
    command = build_command(args.profile, suites)
    if args.snapshot:
        command.extend(["--target", source["target"]])
    records = subprocess.check_output(command, cwd=root, text=True)
    binaries = executables(records, suites)
    env = {**os.environ, "SPLOT_KERNEL": "" if args.alternatives else args.case, "SPLOT_KERNEL_JSON": "2"}
    for key in ("SPLOT_KERNEL_LIST", "SPLOT_KERNEL_SMOKE", "SPLOT_KERNEL_SCREEN", "SPLOT_KERNEL_CALLS",
                "SPLOT_KERNEL_VERIFY", "SPLOT_KERNEL_EXACT"):
        env.pop(key, None)
    env.setdefault("RUST_MIN_STACK", "16777216")
    discovered = {}
    if args.mode == "verify" and not args.exact and not selected:
        seen = set()
        for target, test in suites.items():
            for row in run_suite(binaries[target], target, test, env, root, "list"):
                label = row["selector"]
                if label in seen:
                    raise SystemExit(f"Duplicate kernel label: {label}")
                if not (row["descriptor"] or {}).get("parity"):
                    raise SystemExit(f"No correctness check for {target} / {label}")
                seen.add(label)
                case = Case(target, row["test"], label)
                discovered[case] = row
                selected.append(case)
        if not selected:
            raise SystemExit(f"No kernel labels matched {args.case!r}")
    if selected:
        if args.binaries:
            for target, binary in binaries.items():
                print(f"{target}\t{binary}", file=sys.stderr)

        def read_selected_case(case, mode):
            exact_env = {
                **env,
                "SPLOT_KERNEL_EXACT": "1",
                "SPLOT_KERNEL": case.selector,
            }
            return run_suite(binaries[case.suite], case.suite, case.test, exact_env, root, mode, exact_test=True)

        for row in select_rows(selected, args.mode, read_selected_case):
            case = Case(row["suite"], row["test"], row["selector"])
            if case in discovered:
                require_same_identity(discovered[case], row)
            print(json.dumps(row) if args.json else text_row(row), flush=True)
        return
    routed = None
    if args.exact and not args.alternatives:
        env["SPLOT_KERNEL_EXACT"] = "1"
        if args.suite and moved_suite(args.suite, args.case) and not args.snapshot:
            def discover(target):
                test = SUITES[target]
                if target not in binaries:
                    extra = subprocess.check_output(build_command(args.profile, {target: test}), cwd=root, text=True)
                    binaries.update(executables(extra, {target: test}))
                return run_suite(binaries[target], target, test, env, root, "list")

            try:
                routed = resolve_exact(args.suite, args.case, discover, verify=args.mode == "verify")
            except ValueError as error:
                raise SystemExit(str(error)) from error
            if routed is None:
                raise SystemExit(f"No kernel labels matched {args.case!r}")
            suites = {routed["suite"]: routed["test"]}
    labels = set()
    catalog = []
    for target, test in suites.items():
        binary = binaries[target]
        if args.binaries:
            print(f"{target}\t{binary}", file=sys.stderr)
        if routed:
            rows = ([routed] if args.mode == "list"
                    else run_suite(binary, target, test, env, root, args.mode, exact_test=True))
            if len(rows) != 1:
                raise SystemExit(f"Expected one exact kernel selector {args.case!r}.")
            require_same_identity(routed, rows[0])
        else:
            rows = run_suite(binary, target, test, env, root, args.mode)
        if not args.case and not rows:
            raise SystemExit(f"{target}: no kernel labels reported")
        if args.alternatives or args.snapshot:
            catalog.extend(rows)
            continue
        for row in rows:
            selector = row["selector"]
            if selector in labels:
                raise SystemExit(f"Duplicate kernel label: {selector}")
            labels.add(selector)
            print(json.dumps(row) if args.json else text_row(row), flush=True)
    if args.snapshot:
        try:
            print(json.dumps(snapshot(root, source, binaries, catalog), allow_nan=False))
        except (OSError, ValueError) as error:
            raise SystemExit(str(error)) from error
        return
    if args.alternatives:
        show_alternatives(catalog)
        return
    if not labels:
        raise SystemExit(f"No kernel labels matched {args.case!r}")


if __name__ == "__main__":
    sys.exit(main())
