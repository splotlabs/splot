# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Replay selected public development comparisons. Only inputs in the runs directory are read."""

import argparse
import csv
from pathlib import Path

from compare_temporal import export, options


def studies():
    # Keep controls in separate tables. A single operating point tests the temporal checks only.
    yield "stock-camera", "audit", "audit", "--anchor-passes 1"
    yield "stock-stress", "audit-stress", "audit-stress", "--anchor-passes 1"
    yield "aa-observed", "obsv1", "obsv1", ""
    yield (
        "reordered-camera",
        "audit",
        "obsv1",
        "--targets 500 --keyint 120 --sources BlueSky Bayshore FourPeople",
    )
    yield (
        "reordered-moving",
        "audit-stress",
        "obsv1",
        "--targets 96 --content auto --threads 1 --sources moving --anchor-preset 8 --test-preset 8",
    )
    yield (
        "old-aq",
        "audit",
        "oldaq",
        "--allow-extra-delta --sources BlueSky --anchor-preset 8 --test-preset 8",
    )
    for arm in ("aligned", "w0", "w1", "w2", "w3", "w4"):
        yield (
            arm,
            "obsv1",
            arm,
            "--targets 500 --sources Bayshore FourPeople --anchor-preset 8 --test-preset 8",
        )
    auto = "--content auto --sources moving hold --threads 1 --targets 48 96 192 384"
    for arm, p in (("start-guard", 8), ("start-guard", 10), ("start-step", 8)):
        yield f"{arm}-p{p}", "audit-stress", arm, auto + f" --anchor-preset {p} --test-preset {p}"
    yield "guard-vs-step", "start-guard", "start-step", auto + " --anchor-preset 8 --test-preset 8"
    for mode in ("screen", "natural"):
        yield (
            "guard-" + mode,
            "audit-stress",
            "start-guard",
            f"--content {mode} --sources moving --anchor-preset 8 --test-preset 8",
        )
    for passes in (1, 2):
        pairing = f"--anchor-passes {passes} --test-passes {passes} --test-engine svt"
        yield (
            f"smoke-{passes}p",
            "smoke-3221",
            "smoke-3221",
            pairing + " --anchor-preset 8 --test-preset 5",
        )


def replay(src, dest):
    dest.mkdir(parents=True, exist_ok=False)
    names = []
    for label, left, right, args in studies():
        print(label)
        export(options([str(dest / label), str(src / left), str(src / right), *args.split()]))
        names.append(label)
    # The source tables have already been escaped by bench/tables.py.
    for stem in ("points", "measured", "common", "coverage"):
        with (dest / (stem + ".csv")).open("x", newline="") as stream:
            out = csv.writer(stream, lineterminator="\n")
            for i, label in enumerate(names):
                with (dest / label / (stem + ".csv")).open(newline="") as fh:
                    rows = csv.reader(fh)
                    header = next(rows)
                    if i == 0:
                        first = header
                        out.writerow(["study", *header])
                    elif first != header:
                        raise ValueError(f"{label} changed {stem} schema")
                    out.writerows([label, *row] for row in rows)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("runs", type=Path)
    cli.add_argument("out", type=Path)
    args = cli.parse_args()
    replay(args.runs, args.out)
