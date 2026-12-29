# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Test local fallbacks under fixed per-admission probe mass. No change to plan or coder."""

import argparse
import collections
import itertools
import json
from pathlib import Path
from statistics import fmean

import confidence
import traces
from measure import digest
from tables import save

MODES = ("duration", "complexity", "layer")
FIELDS = (
    "display",
    "group",
    "kind",
    "layer",
    "tlayer",
    "flags",
    "refs",
    "primary",
    "complexity",
    "min_complexity",
)
FIXED_STEP = 1568


def reasons(a, b):
    if a["display"] != b["display"]:
        raise ValueError("use display identity")
    missing = (a["kind"] == "Display") != (b["kind"] == "Display")
    role = (
        a["kind"] != b["kind"]
        or a["layer"] != b["layer"]
        or a["tlayer"] != b["tlayer"]
        or (a["flags"] ^ b["flags"]) & 112
    )
    tests = {
        "display": missing,
        "role": role,
        "row": (a["flags"] ^ b["flags"]) & 8,
        "refs": a["refs"] != b["refs"],
        "anchor": a["primary"] != b["primary"],
    }
    return tuple(k for k, v in tests.items() if v)


def local(row, depth, mode):
    if row["kind"] == "Display":
        return 0
    if mode == "duration":
        return 1
    cost = row.get("complexity") or 0
    if not cost or mode == "complexity":
        return cost
    if mode != "layer":
        raise ValueError("unknown local estimate")
    role = 0 if row["kind"] == "Key" else 1 + min(row["layer"], 2)
    if row["flags"] & 8:
        return cost * (512, 12, 6, 4)[role]
    value = cost * (40, 32, 17, 11)[role]
    floor = row["min_complexity"]
    unit = 128 << (depth - 8)
    step = FIXED_STEP
    if role == 3 and cost > floor:
        activity = cost * unit
        divisor = (step * (3 * activity + step * floor) + 2 * activity) // (4 * activity)
        value = value * step // divisor
    return value


def distribute(total, shares):
    if total < 0 or not shares or min(shares) < 0:
        raise ValueError("invalid group")
    mass = sum(shares)
    if not mass:
        shares = [1] * len(shares)
        mass = len(shares)
    cumulative = [v * total // mass for v in itertools.accumulate(shares, initial=0)]
    return [b - a for a, b in itertools.pairwise(cumulative)]


def update(a, b, depth, mode, mix):
    if not a or len(a) != len(b) or mix not in (0, 1, 2):
        raise ValueError("bad group or dose")
    paid = [r["bits"] for r in a]
    changed = [reasons(x, y) for x, y in zip(a, b, strict=True)]
    change = any(changed)
    if not mix or not change:
        return paid
    shares = [local(r, depth, mode) for r in b]
    if not sum(shares):
        shares = [local(r, depth, "duration") for r in b]
    target = distribute(sum(paid), shares)
    combined = [(2 - mix) * x + mix * y for x, y in zip(paid, target, strict=True)]
    return distribute(sum(paid), combined)


def tv(costs, labels, spans):
    def share(x):
        total = sum(x)
        if not total:
            return [(hi - lo) / len(x) for lo, hi in spans]
        return [sum(x[lo:hi]) / total for lo, hi in spans]

    return sum(abs(x - y) for x, y in zip(share(costs), share(labels), strict=True)) / 2


def evaluate(rows, mode, mix, depth):
    costs = []
    actual = []
    spans = []
    changes = collections.Counter()
    mismatch_bits = 0
    changed_spans = 0
    affected = 0
    layers = 0
    moved = 0
    for start, items in itertools.groupby(rows, key=lambda x: x[1]["group"]):
        a, b = map(list, zip(*items, strict=True))
        end = start + len(b)
        if start != len(costs) or [r["display"] for r in b] != list(range(start, end)):
            raise ValueError("missing or reordered displays")
        nominal = [r["bits"] for r in a]
        before = sum(nominal)
        group = [{k: r[k] for k in FIELDS} for r in b]
        named = [reasons(x, y) for x, y in zip(a, group, strict=True)]
        for reasons_at_i in named:
            changes.update(reasons_at_i)
        if any(named):
            mismatch_bits += before
            changed_spans += 1
        after = update(a, group, depth, mode, mix)
        if min(after) < 0 or sum(after) != before:
            raise ValueError("changed group budget")
        delta = [y - x for x, y in zip(nominal, after, strict=True)]
        by_layer = collections.Counter()
        for d, r in zip(delta, group, strict=True):
            by_layer[-1 if r["kind"] == "Display" else r["layer"]] += d
        layers += len(by_layer)
        affected += sum(v != 0 for v in by_layer.values())
        moved += sum(abs(d) for d in delta)
        spans.append((start, end))
        costs.extend(after)
        actual.extend(r["bits"] for r in b)
    n = len(actual)
    return {
        "fallback": mode,
        "halves": mix,
        "frames": n,
        "spans": len(spans),
        "fallback_spans": changed_spans,
        "fallback_fraction": mismatch_bits / max(1, sum(costs)),
        "changed_layers": affected,
        "layers": layers,
        "moved_fraction": moved / (2 * max(1, sum(costs))),
        **{k: changes[k] for k in ("display", "role", "row", "refs", "anchor")},
        "tv1": tv(costs, actual, [(i, i + 1) for i in range(n)]),
        "tv8": tv(costs, actual, [(i, min(n, i + 8)) for i in range(0, n, 8)]),
        "tv_plan": tv(costs, actual, spans),
    }


def run(root, split):
    result = []
    confidence.collect(root, split)
    for path in sorted(root.glob("*/scored.json")):
        data = json.loads(path.read_text())
        folder = path.parent
        a, b = traces.load(folder)
        rows = list(zip(a, b, strict=True))
        prefix = {k: data[k] for k in ("id", "title_id", "input_sha256", "depth", "split")}
        prefix["trace_sha256"] = digest(folder / "trace.csv")
        for mode, dose in [("raw", 0), *itertools.product(MODES, (1, 2))]:
            result.append(prefix | evaluate(rows, mode, dose, data["depth"]))
    return result


def pooled(data):
    groups = collections.defaultdict(list)
    for row in data:
        groups[row["fallback"], row["halves"], row["title_id"]].append(row)
    for (mode, dose, title), items in groups.items():
        yield {
            "fallback": mode,
            "halves": dose,
            "title_id": title,
            "split": items[0]["split"],
            **{k: fmean(p[k] for p in items) for k in ("tv1", "tv8", "tv_plan")},
        }


def compare(data):
    scores = collections.defaultdict(list)
    for row in pooled(data):
        scores[row["fallback"], row["halves"]].append(row)
    rows = []
    for (mode, dose), items in scores.items():
        rows.append(
            {
                "fallback": mode,
                "halves": dose,
                "titles": len(items),
                "split": items[0]["split"],
                **{k: fmean(p[k] for p in items) for k in ("tv1", "tv8", "tv_plan")},
            }
        )
    return sorted(rows, key=lambda r: (r["tv1"], r["tv8"], r["halves"]))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("cal", type=Path)
    cli.add_argument("dev", type=Path)
    cli.add_argument("prefix", type=Path)
    args = cli.parse_args()
    train = run(args.cal, "cal")
    order = compare(train)
    print(
        "Selected by predeclared title average of display then 8-frame distance",
        order[0],
        flush=True,
    )
    test = run(args.dev, "dev")
    if {p["title_id"] for p in train} & {p["title_id"] for p in test}:
        raise ValueError("split overlap")
    summary = order + compare(test)
    save(args.prefix.with_suffix(".summary.csv"), summary, list(summary[0]))
    save(args.prefix.with_suffix(".points.csv"), train + test, list(train[0]))
