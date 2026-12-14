# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Select exact fixtures from the common kernel workload manifest."""

import statistics
import tomllib
from typing import NamedTuple

from kernel_provenance import dump
from kernel_records import source_name
from kernel_stats import implementation_source, workload_identity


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


# These crate-local libtests own cases that moved from reconstruction_filters or splot_decode.
_RECON_FILTER_TESTS = frozenset({
    "cdef_filter::segment::tests::kernel_timing_cdef_pair",
    "cdef_filter::segment::tests::kernel_timing_cdef_segment",
    "cdef_filter::tests::kernel_timing_cdef_block",
    "cdef_filter::tests::kernel_timing_cdef_direction",
    "deblock_filter::edges::tests::kernel_timing_deblock_edges",
    "gdf_filter::wide_tests::kernel_timing_gdf",
    "gdf_filter::wide_tests::kernel_timing_gdf_tile",
    "intra::public_prediction::kernel_timing_public_intra",
    "pc_wiener::tests::kernel_timing_pc_wiener",
    "wienerns_chroma_filter::tests::kernel_timing_wiener_chroma",
    "wienerns_filter::tests::kernel_timing_wiener_luma",
    "workspace::workspace_interintra::bawp_tests::kernel_timing_bawp",
})


def moved_suite(suite, selector):
    if suite == "recon_filter_kernels" and selector.startswith("recon/"):
        return "splot_recon"
    if suite == "splot_decode" and selector.startswith("gdf/"):
        return "splot_recon"
    return None


def suite_owns_case(suite, row):
    return row["suite"] == suite or (
        row["suite"] == moved_suite(suite, row["selector"])
        and row["test"] in _RECON_FILTER_TESTS
    )


def resolve_exact(suite, selector, discover, *, verify=False):
    rows = discover(suite)
    if len(rows) > 1:
        raise ValueError(f"Expected one exact kernel selector {selector!r}.")
    if (not rows or verify and not (rows[0]["descriptor"] or {}).get("parity")) and (
        fallback := moved_suite(suite, selector)
    ):
        moved = [row for row in discover(fallback) if suite_owns_case(suite, row)]
        if len(moved) > 1:
            raise ValueError(f"Expected one exact kernel selector {selector!r}.")
        if moved and (not rows or (moved[0]["descriptor"] or {}).get("parity")):
            return moved[0]
    return next(iter(rows), None)


def require_same_identity(before, after):
    for key, value in before.items():
        if key != "mode" and after.get(key) != value:
            raise SystemExit(f"The {key} of {before['selector']} changed after {before['mode']}.")


def select_rows(cases, mode, read_case, *, discovered=None):
    def checked(case, operation):
        before = discovered.get(case) if discovered else None
        rows = [before] if before and operation == "list" else read_case(case, operation)
        if len(rows) != 1 or tuple(rows[0][k] for k in ("suite", "test", "selector")) != case:
            raise SystemExit(f"Expected one exact fixture for {case.suite} / {case.test} / {case.selector}.")
        row, = rows
        parity_required = operation not in ("list", "smoke") or before is None
        if row["mode"] != operation or (parity_required and (row["descriptor"] or {}).get("parity") is not True):
            raise SystemExit(f"Invalid {operation} record for {case.selector}. Check its parity fixture.")
        if before:
            require_same_identity(before, row)
        return row

    if mode in ("list", "verify") or (mode == "smoke" and discovered):
        yield from (checked(case, mode) for case in cases)
        return
    verified = [checked(case, "verify") for case in cases]
    for case, before in zip(cases, verified):
        row = checked(case, mode)
        require_same_identity(before, row)
        yield row


def comparable_case(row):
    implementation, kind, _ = implementation_source(row)
    return (implementation not in ("unknown", "copy-only") and kind != "control"
            and row["workload_id"] and row["input_fingerprint"]
            and (row["descriptor"] or {}).get("parity") is True)


def preferred_rows(rows):
    """Use the typed source when two records describe the same observation."""
    observations = {}
    for row in rows:
        fields = {k: v for k, v in row.items() if k not in ("implementation_kind", "implementation_isa")}
        observations.setdefault(dump(fields), []).append(row)
    for versions in observations.values():
        typed = [row for row in versions if implementation_source(row)[1] != "unknown"]
        yield from typed or versions


def implementations(rows):
    groups = {}
    for row in filter(comparable_case, preferred_rows(rows)):
        key = dump((row["suite"], implementation_source(row), row.get("producer")))
        groups.setdefault(key, []).append(row)
    for _, cases in sorted(groups.items()):
        sample = min(cases, key=lambda row: (row["production_dispatch"] is not False, row["selector"],
                                             row["requested_policy"] != "auto", row["requested_policy"]))
        implementation, kind, isa = implementation_source(sample)
        result = {
            "suite": sample["suite"], "selector": sample["selector"],
            "requested_policy": sample["requested_policy"],
            "implementation": implementation, "implementation_kind": kind,
            "implementation_isa": isa, "production_dispatch": sample["production_dispatch"],
            "case_count": len({row["selector"] for row in cases}),
        }
        if "producer" in sample:
            result["producer"] = sample["producer"]
        yield result


def text_implementation(row):
    count = row["case_count"]
    noun = "case" if count == 1 else "cases"
    text = (f"{row['suite']}\t{row['selector']}\t{row['implementation']}\t{source_name(row)}\t"
            f"{count} {noun}\tpolicy {row['requested_policy']}")
    if row["production_dispatch"]:
        text += "\tproduction dispatch"
    if "producer" in row:
        from kernel_catalog import text_producer

        text += "\t" + text_producer(row["producer"]) + f" / {row['producer']['profile']}"
    return text


def alternative_groups(rows, case="", exact=False):
    groups = {}
    for row in filter(comparable_case, preferred_rows(rows)):
        key = (row["suite"], *workload_identity(row))
        groups.setdefault(key, []).append(row)
    for (suite, *_), group in sorted(groups.items()):
        if not any(row["selector"] == case if exact else case in row["selector"] for row in group):
            continue
        if len({row["implementation"] for row in group}) == 1:
            sources = {source for source in map(implementation_source, group) if source[1] != "unknown"}
            if len(sources) < 2:
                continue
        fields = ("implementation", "selector", "test", "requested_policy", "resolved_backend",
                  "production_dispatch")
        options = sorted(group, key=lambda row: tuple(row[field] for field in fields))
        alternatives = []
        for row in options:
            _, kind, isa = implementation_source(row)
            result = {field: row[field] for field in fields}
            result.update(implementation_kind=kind, implementation_isa=isa)
            if "producer" in row:
                result["producer"] = row["producer"]
            alternatives.append(result)
        yield {
            "suite": suite,
            **{field: group[0][field] for field in ("workload_id", "descriptor", "input_fingerprint")},
            "alternatives": alternatives,
        }


def text_alternatives(group):
    header = f"{group['suite']}\t{group['workload_id']}\t{group['input_fingerprint']}"
    lines = [header]
    for row in group["alternatives"]:
        boundary = "production dispatch" if row["production_dispatch"] else "direct"
        if "producer" in row:
            from kernel_catalog import text_producer

            boundary += "\t" + text_producer(row["producer"])
        lines.append(
            f"  {row['implementation']}\t{source_name(row)}\t{row['selector']}\t{row['test']}\t"
            f"{row['resolved_backend']}\t{boundary}"
        )
    return "\n".join(lines)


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
