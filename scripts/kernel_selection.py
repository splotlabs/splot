# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Select exact fixtures from the common kernel workload manifest."""

import statistics
import tomllib
from typing import NamedTuple

from kernel_records import source_name


class Case(NamedTuple):
    suite: str
    test: str
    selector: str


def selection(root, name, suites, suite_filter=None):
    with (root / "tests/perf/kernel-selection.toml").open("rb") as source:
        manifest = tomllib.load(source)
    chosen = []
    seen = set()
    for group in manifest["group"]:
        suite = group["suite"]
        test = group["test"]
        if suite not in suites or not test:
            raise SystemExit(f"Invalid suite or test in kernel selection: {suite!r}, {test!r}")
        for key in ("quick", "wider"):
            for selector in group[key]:
                if not selector or selector in seen:
                    raise SystemExit(f"Empty or duplicate selector in kernel selection: {selector!r}")
                seen.add(selector)
                if key == name and (suite_filter is None or suite == suite_filter):
                    chosen.append(Case(suite, test, selector))
    if not chosen:
        raise SystemExit(f"No kernel fixtures in {name!r} match suite {suite_filter!r}.")
    return chosen


def select_rows(cases, mode, read_case):
    def checked(case, operation):
        rows = read_case(case, operation)
        if len(rows) != 1 or tuple(rows[0][k] for k in ("suite", "test", "selector")) != case:
            raise SystemExit(f"Expected one exact fixture for {case.suite} / {case.test} / {case.selector}.")
        row, = rows
        if row["mode"] != operation or (row["descriptor"] or {}).get("parity") is not True:
            raise SystemExit(f"Invalid {operation} record for {case.selector}. Check its parity fixture.")
        return row

    if mode in ("list", "verify"):
        yield from (checked(case, mode) for case in cases)
        return
    verified = [checked(case, "verify") for case in cases]
    for case, before in zip(cases, verified):
        row = checked(case, mode)
        for key, value in before.items():
            if key != "mode" and row.get(key) != value:
                raise SystemExit(f"The {key} of {case.selector} changed after verification.")
        yield row


def text_row(row):
    mode = row["mode"]
    if mode == "list":
        value = f"{row['implementation']}\t{source_name(row)}"
    elif mode in ("verify", "smoke"):
        value = "parity passed" if mode == "verify" else "smoke passed"
    else:
        calls = row["calls_per_batch"]
        samples = [batch / calls for batch in row["batch_ns"]]
        value = (
            f"{statistics.median(samples):.2f} ns/call\t"
            f"[{min(samples):.2f}, {max(samples):.2f}]\t{calls} calls/batch"
        )
    return f"{row['suite']}\t{row['selector']}\t{value}"
