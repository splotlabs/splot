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
    Case, alternative_groups, implementations, moved_suite, preferred_rows, resolve_exact,
    select_rows, selection, text_alternatives, text_implementation, text_row,
)


SUITES = {
    "splot_core": "kernel_timing_",
    "splot_decode": "kernel_timing_",
    "splot_encode": "encoder_kernel_timings",
    "splot_recon": "kernel_timing_",
    "recon_filter_kernels": "reconstruction_filters",
    "motion_transform_kernels": "",
}


def executables(records, suites, artifacts=None):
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
            if artifacts is not None:
                artifacts[name] = {key: record[key] for key in ("profile", "features")}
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
    parser.add_argument("--json", action="store_true", help="print JSON records")
    parser.add_argument("--exact", action="store_true", help="match the complete case selector")
    parser.add_argument("--selection", choices=("quick", "wider"), help="run a named fixture selection")
    views = parser.add_mutually_exclusive_group()
    views.add_argument("--alternatives", action="store_true", help="group comparable implementations in list output")
    views.add_argument("--implementations", action="store_true", help="list implementation IDs and examples with parity checks")
    views.add_argument("--implementation", metavar="ID", help="list every case with this exact implementation ID")
    views.add_argument("--inventory", action="store_true", help="audit declared kernel bodies against discovered or saved cases")
    catalogs = parser.add_mutually_exclusive_group()
    catalogs.add_argument("--snapshot", action="store_true", help="export discovery with native build provenance")
    catalogs.add_argument("--catalog", type=Path, action="append", help="list saved snapshots offline; repeat to join")
    args = parser.parse_args()
    grouped = args.alternatives or args.implementations or args.inventory
    if args.implementation is not None and args.mode != "list":
        parser.error("Use --implementation with list.")
    if grouped and (args.mode != "list" or args.selection or args.snapshot):
        parser.error("Use --alternatives, --implementations or --inventory with list, without --selection or --snapshot.")
    if args.selection and (args.case or args.exact):
        parser.error("--selection cannot be used with --case or --exact")
    if args.exact and not args.case:
        parser.error("--exact requires --case")
    if args.snapshot or args.catalog:
        if args.mode != "list" or args.selection or args.binaries:
            parser.error("Use --snapshot and --catalog with list, without --selection or --binaries.")

    def matches_id(row):
        return args.implementation is None or row["implementation"] == args.implementation

    def matches(row):
        return matches_id(row) and (not args.suite or row["suite"] == args.suite) and (
            row["selector"] == args.case if args.exact else args.case in row["selector"]
        )

    def show_groups(rows):
        if args.inventory:
            from kernel_inventory import build_inventory, load_declarations, text_inventory

            declarations = load_declarations(root)
            groups = build_inventory(rows, declarations)
            if args.case:
                groups = [
                    entry for entry in groups
                    if (entry["body_id"] == args.case or entry["operation"] == args.case
                        if args.exact else (args.case in entry["body_id"] or args.case in entry["operation"]))
                ]
            format_group = text_inventory
        elif args.implementations:
            groups, format_group = implementations(filter(matches, rows)), text_implementation
        else:
            groups, format_group = alternative_groups(rows, args.case, args.exact), text_alternatives
        for group in groups:
            print(json.dumps(group) if args.json else format_group(group), flush=True)

    if args.catalog:
        from kernel_catalog import read_catalogs, text_producer

        try:
            rows = list(read_catalogs(args.catalog, SUITES))
        except ValueError as error:
            raise SystemExit(str(error)) from error
        if grouped:
            show_groups(row for row in rows if not args.suite or row["suite"] == args.suite)
        else:
            matched = filter(matches, rows)
            if args.implementation is not None:
                matched = preferred_rows(matched)
            for row in matched:
                source = row.pop("producer")
                print(json.dumps({"producer": source, "case": row}) if args.json
                      else f"{text_row(row)}\t{text_producer(source)}")
        return
    if args.snapshot:
        from kernel_catalog import binary_digests, producer, snapshot

        try:
            source = producer(root, args.profile)
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            raise SystemExit(str(error)) from error
    elif args.inventory:
        from kernel_catalog import binary_digests, host_info

        try:
            source = {**host_info(root), "profile": args.profile}
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            raise SystemExit(str(error)) from error

    selected = selection(root, args.selection, SUITES, args.suite) if args.selection else []
    targets = {case.suite for case in selected} or ({args.suite} if args.suite else SUITES.keys())
    suites = {name: test for name, test in SUITES.items() if name in targets}
    def build(targets):
        command = build_command(args.profile, targets)
        if args.snapshot or args.inventory:
            command.extend(["--target", source["target"]])
        records = subprocess.check_output(command, cwd=root, text=True)
        return executables(records, targets, source["artifacts"]) if args.snapshot else executables(records, targets)

    binaries = build(suites)
    if args.snapshot or args.inventory:
        try:
            source["binaries"] = binary_digests(binaries)
        except OSError as error:
            raise SystemExit(str(error)) from error
    env = {**os.environ, "SPLOT_KERNEL": "" if (args.alternatives or args.inventory) else args.case, "SPLOT_KERNEL_JSON": "2"}
    for key in ("SPLOT_KERNEL_LIST", "SPLOT_KERNEL_SMOKE", "SPLOT_KERNEL_SCREEN", "SPLOT_KERNEL_CALLS",
                "SPLOT_KERNEL_VERIFY", "SPLOT_KERNEL_EXACT"):
        env.pop(key, None)
    env.setdefault("RUST_MIN_STACK", "16777216")
    if args.exact and not (args.alternatives or args.inventory):
        env["SPLOT_KERNEL_EXACT"] = "1"

    discovered = {}
    check_parity = args.mode == "verify" or (args.mode in ("time", "screen") and bool(args.case))
    if not selected and not (args.snapshot or grouped) and (args.exact or check_parity):
        def discover(target):
            test = SUITES[target]
            if target not in binaries:
                binaries.update(build({target: test}))
            return run_suite(binaries[target], target, test, env, root, "list")

        if args.exact and args.suite and moved_suite(args.suite, args.case):
            try:
                routed = resolve_exact(args.suite, args.case, discover, verify=check_parity)
            except ValueError as error:
                raise SystemExit(str(error)) from error
            rows = [routed] if routed is not None else []
        else:
            rows = [row for target in suites for row in discover(target)]
        labels = set()
        for row in rows:
            label = row["selector"]
            if label in labels:
                raise SystemExit(f"Duplicate kernel label: {label}")
            if check_parity and not (row["descriptor"] or {}).get("parity"):
                raise SystemExit(f"No correctness check for {row['suite']} / {label}")
            labels.add(label)
            case = Case(row["suite"], row["test"], label)
            discovered[case] = row
            selected.append(case)
        if not selected:
            raise SystemExit(f"No kernel labels matched {args.case!r}")
    if selected:
        if args.binaries:
            for target in dict.fromkeys(case.suite for case in selected):
                print(f"{target}\t{binaries[target]}", file=sys.stderr)

        def read_selected_case(case, mode):
            exact_env = {
                **env,
                "SPLOT_KERNEL_EXACT": "1",
                "SPLOT_KERNEL": case.selector,
            }
            return run_suite(binaries[case.suite], case.suite, case.test, exact_env, root, mode, exact_test=True)

        rows = select_rows(selected, args.mode, read_selected_case, discovered=discovered)
        for row in filter(matches_id, rows):
            print(json.dumps(row) if args.json else text_row(row), flush=True)
        return
    labels = set()
    catalog = []
    for target, test in suites.items():
        binary = binaries[target]
        if args.binaries:
            print(f"{target}\t{binary}", file=sys.stderr)
        rows = run_suite(binary, target, test, env, root, args.mode)
        if not args.case and not rows:
            raise SystemExit(f"{target}: no kernel labels reported")
        rows = filter(matches_id, rows)
        if grouped or args.snapshot:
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
    if grouped:
        if args.inventory:
            catalog = [
                {
                    **row,
                    "producer": {
                        "target": source["target"],
                        "cpu": source["cpu"],
                        "profile": source["profile"],
                        "host_features": source.get("host_features"),
                        "binary_sha256": source["binaries"][row["suite"]],
                        **({"affinity_cpus": source["affinity_cpus"]} if "affinity_cpus" in source else {}),
                    },
                }
                for row in catalog
            ]
        try:
            show_groups(catalog)
        except ValueError as error:
            raise SystemExit(str(error)) from error
        return
    if not labels and args.implementation is None:
        raise SystemExit(f"No kernel labels matched {args.case!r}")


if __name__ == "__main__":
    sys.exit(main())
