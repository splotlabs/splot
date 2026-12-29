# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Test soft probe gates without consulting future pass-two labels or plan decisions."""

import argparse
import itertools
import json
import math
from collections import defaultdict
from pathlib import Path
from statistics import mean

import numpy as np

from measure import digest
from step_fit import CAL
from tables import save
from traces import load

EDGE = ["raw_n", "raw_d", "raw_c", "raw_hi", "scaled_n", "scaled_d", "scaled_c", "scaled_hi"]
CACHE = [
    "reference",
    "n",
    "intra",
    "vis_n",
    "visibility",
    "pairs",
    "cost",
    "error",
    "inter",
    "motion",
    "best",
]
DEV = {
    "flash-cut",
    "mixed-ui",
    "thin-text",
    "animation",
    "BlueSky",
    "Bayshore",
    "FourPeople",
    "RedKayak",
}
EXPECT = {
    "SPLOT_RND_BOUND": "probe",
    "SPLOT_RND_EVIDENCE": "1",
    "SPLOT_RND_PLAN": "aligned",
    "SPLOT_RND_ROW": "source",
}
# Each multiplier is quantized to a quarter. Fixed trials have no gated fallback.
GATES = (
    "fixed",
    "reference",
    "gradient",
    "edge",
    "curvature",
    "inter",
    "motion",
    "mse",
    "scene",
    "screen",
    "joint",
    "texture",
    "header",
)
FIXED = [("fixed", "duration", i) for i in range(5)]
RULES = FIXED + list(itertools.product(GATES[1:], ("duration", "local"), range(1, 5)))


def log_rows(log, count):
    indexed = {}
    for line in log.splitlines():
        tokens = line.split()
        if not tokens or tokens[0] not in ("edge", "cached"):
            continue
        items = [t.split("=") for t in tokens[1:]]
        fields = ["pass", "display", *(EDGE if tokens[0] == "edge" else CACHE)]
        if [t[0] for t in items] != fields or any(
            len(t) != 2 or not t[1].isdecimal() for t in items
        ):
            raise ValueError("unrecognized evidence")
        row = {k: int(v) for k, v in items}
        key = tokens[0], row.pop("pass"), row.pop("display")
        if key[1] == 2:
            continue
        if key in indexed or key[1] != 1 or key[2] >= count:
            raise ValueError("duplicate or misaligned evidence")
        if key[0] == "cached":
            n, p = row["n"], row["pairs"]
            if (
                p not in (0, n)
                or row["motion"] > p
                or row["inter"] > p
                or row["best"] > min(row["cost"], row["intra"])
            ):
                raise ValueError("invalid motion evidence")
            if not p and (row["cost"] or row["error"]):
                raise ValueError("missing motion has residual")
        elif any(row[b + "_n"] > 2048 or row[b + "_hi"] > row[b + "_n"] for b in ("raw", "scaled")):
            raise ValueError("invalid edge counters")
        indexed[key] = row
    if len(indexed) != count * 2:
        raise ValueError("incomplete evidence")
    return [indexed["edge", 1, i] | indexed["cached", 1, i] for i in range(count)]


def collect(root, split, expected_settings=EXPECT):
    result = []
    inputs = set()
    sources = (
        {"ParkJoy", "SparksElevator"}
        if split == "cal"
        else {"BlueSky", "Bayshore", "FourPeople", "RedKayak"}
    )
    generated = (CAL if split == "cal" else DEV) - sources
    expected = set(
        itertools.product(
            generated, (8, 10), ("30",) if split == "cal" else ("30000/1001", "60000/1001")
        )
    )
    expected |= {(s, None, None) for s in sources}
    for path in sorted(root.glob("*/scored.json")):
        m = json.loads(path.read_text())
        folder = path.parent
        name = m["title_id"]
        case = (name, None, None) if name in sources else (name, m["depth"], m["fps"])
        if case not in expected or m["target_kbps"] != (500 if name in sources else 96):
            raise ValueError(f"{path} duplicate or unexpected format")
        expected.remove(case)
        if (
            m["id"] != folder.name
            or m["split"] != split
            or name not in (CAL if split == "cal" else DEV)
            or m["experiment"] != expected_settings
            or m["threads"] != 1
            or m["content"] != "auto"
            or m["extra"]
            or m["preset"] != 8
            or m["passes"] != 2
            or m["keyint"] != 120
            or not m["trace"]
        ):
            raise ValueError(f"{path} unexpected stream")
        if (
            digest(folder / "out.ivf") != m["ivf_sha256"]
            or digest(Path(m["source"])) != m["input_sha256"]
            or m["input_sha256"] in inputs
            or not m["raw_sha256"]
        ):
            raise ValueError(f"{path} unverified or duplicate material")
        inputs.add(m["input_sha256"])
        x, y = load(folder)
        evidence = log_rows((folder / "encode1.stderr").read_text(), m["frames"])
        for a, b, e in zip(x, y, evidence, strict=True):
            if any(
                r["kind"] != "Display" and (r["q"] != 128 or r["attempts"] != 1) for r in [a, b]
            ):
                raise ValueError("expected single attempt at fixed step")
            result.append(
                dict(
                    id=m["id"],
                    title=name,
                    split=split,
                    depth=m["depth"],
                    display=a["display"],
                    group=b["group"],
                    flags=a["flags"],
                    probe=a["bits"],
                    label=b["bits"],
                    probe_display=a["display_bits"],
                    label_display=b["display_bits"],
                    match=int(not (b["role_diff"] or b["ref_diff"] or b["anchor_diff"])),
                    complexity=b["complexity"],
                    **e,
                )
            )
    if expected:
        raise ValueError(f"missing titles {expected}")
    return result


def normalized(values):
    a = np.asarray(values, dtype=float)
    if a.ndim != 1 or len(a) == 0 or not np.isfinite(a).all() or a.min() < 0:
        raise ValueError("invalid mass vector")
    if a.max() == 0:
        return np.full_like(a, 1 / len(a))
    a = a / a.max()
    return a / a.sum()


def blend(probe, quarters):
    if quarters not in range(5):
        raise ValueError("quarter required")
    p = normalized(probe)
    return (p * quarters + (4 - quarters) / len(p)) / 4


def gate(r):
    def retained(field):
        raw = r["raw_" + field] * r["scaled_n"]
        small = r["scaled_" + field] * r["raw_n"]
        if not r["raw_n"] or not r["scaled_n"]:
            return 0.0
        return min(1.0, small / raw) if raw else 1.0

    def quarter(f):
        return min(4, max(0, int(4 * f + 0.5))) / 4

    p = r["pairs"]
    intra = r["intra"]
    # Missing motion is neutral at a key, otherwise fall back to the local plan.
    absent = 1.0 if r["flags"] & 64 else 0.0
    gradient = retained("d")
    curvature = retained("c")
    edge = retained("hi")
    inter = 1 - r["best"] / intra if p and intra else absent
    motion = 1 - r["motion"] / p if p else absent
    mse = 1 / (1 + math.sqrt(r["error"] / (16 * p)) / 8) if p else absent
    scene = 0 if r["flags"] & 4 else 0.5 if r["flags"] & 2 else 1.0
    screen = 0.5 if r["flags"] & 8 else 1.0
    return {
        "gradient": quarter(gradient),
        "edge": quarter(edge),
        "curvature": quarter(curvature),
        "inter": quarter(inter),
        "motion": quarter(motion),
        "mse": quarter(mse),
        "scene": scene,
        "screen": screen,
        "joint": quarter(min(gradient, (inter + mse) / 2, scene)),
        "texture": quarter(max(0.5, curvature)),
        "header": 1.0,
        "fixed": 1.0,
        "reference": 1.0,
    }


def spans(groups):
    n = len(groups)
    if not n:
        raise ValueError("empty plan")
    start = np.flatnonzero(np.r_[True, groups[1:] != groups[:-1]])
    if not np.array_equal(groups[start], start):
        raise ValueError("discontinuous plan")
    return list(zip(start, [*start[1:], n], strict=True))


class Stream:
    def __init__(self, rows):
        def vector(field):
            return np.array([r[field] for r in rows])

        self.title = rows[0]["title"]
        self.id = rows[0]["id"]
        self.n = len(rows)
        if not np.array_equal(vector("display"), np.arange(self.n)):
            raise ValueError("invalid displays")
        self.spans = spans(vector("group"))
        self.probe = vector("probe")
        self.label = normalized(vector("label"))
        self.match = vector("match")
        self.local = vector("complexity")
        features = [gate(r) for r in rows]
        self.gates = {k: np.array([g[k] for g in features]) for k in GATES}
        self.splits = {f"tv{k}": np.arange(0, self.n, k) for k in (1, 2, 4, 8)}
        self.splits["tv_plan"] = np.array([lo for lo, _ in self.spans])

    def allocate(self, rule):
        mode, how, q = rule
        if mode == "fixed":
            return blend(self.probe, q)
        w = q / 4
        c = self.gates[mode]
        p = self.probe
        if mode == "texture":
            p = p / c
        if mode == "header":
            # 40 payload bits is the shortest probe packet in the calibration logs.
            p = p + 3 * np.maximum(p - 40, 0)
        known = normalized(p)
        weight = w * c
        mass = normalized((1 - weight) / self.n + weight * known)
        # Replan only the admitted span. All later spans retain probe-only mass.
        suffix = np.cumsum(mass[::-1])[::-1]
        left = 1.0
        out = np.zeros_like(mass)
        for lo, hi in self.spans:
            v = slice(lo, hi)
            span = mass[v].sum()
            nominal = span / suffix[lo] if suffix[lo] else (hi - lo) / (self.n - lo)
            match = self.match[v]
            trust = weight[v] * match
            fraction = nominal if match.all() else (hi - lo) / (self.n - lo)
            grant = left * min(1.0, fraction) if hi < self.n else left
            fallback = (
                normalized(self.local[v]) if how == "local" else np.full(hi - lo, 1 / (hi - lo))
            )
            parts = trust * known[v] + (1 - trust) * fallback * (hi - lo) / self.n
            out[v] = grant * normalized(parts)
            left -= grant
        if not np.isclose(out.sum(), 1.0) or out.min() < 0:
            raise ValueError("conservation")
        return out

    def scores(self, allocation):
        delta = allocation - self.label
        return {
            key: float(0.5 * np.abs(np.add.reduceat(delta, begin)).sum())
            for key, begin in self.splits.items()
        }


def evaluate(streams):
    results = []
    for s in streams:
        for rule in RULES:
            name, how, q = rule
            results.append(
                dict(
                    id=s.id,
                    title=s.title,
                    mode=name,
                    fallback=how,
                    quarters=q,
                    **s.scores(s.allocate(rule)),
                )
            )
    return results


def grouped(results):
    buckets = defaultdict(list)
    for row in results:
        rule = (row["mode"], row["fallback"], row["quarters"])
        buckets[rule, row["title"]].append(row["tv8"])
    return {k: mean(v) for k, v in buckets.items()}


def choose(train, check):
    def loss(a, r, names):
        return mean(a[r, t] for t in names)

    cal = sorted({t for _, t in train})
    dev = sorted({t for _, t in check})
    if set(cal) & set(dev) or len(cal) < 2:
        raise ValueError("invalid split")
    summary = []
    for kind in [*GATES, "gated", "all"]:
        pool = [
            r
            for r in RULES
            if kind == "all" or r[0] == kind or (kind == "gated" and r[0] != "fixed")
        ]
        best = min(pool, key=lambda r: loss(train, r, cal))
        outer = []
        for t in cal:
            r = min(pool, key=lambda rule: loss(train, rule, [k for k in cal if k != t]))
            outer.append(train[r, t])
        summary.append(
            {
                "family": kind,
                "mode": best[0],
                "fallback": best[1],
                "quarters": best[2],
                "fit": loss(train, best, cal),
                "cv": mean(outer),
                "cv_worst": max(outer),
                "dev": loss(check, best, dev),
                "dev_worst": max(check[best, t] for t in dev),
            }
        )
    return summary


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("cal", type=Path)
    ap.add_argument("dev", type=Path)
    ap.add_argument("out", type=Path)
    args = ap.parse_args()
    scores, rows = [], []
    for split, root in [("cal", args.cal), ("dev", args.dev)]:
        records = collect(root, split)
        rows += records
        streams = [Stream(list(rs)) for _, rs in itertools.groupby(records, key=lambda r: r["id"])]
        scores.append(evaluate(streams))
        print(split, len(records), len(streams), sum(r["match"] == 0 for r in records))
    summary = choose(*map(grouped, scores))
    for label, items in [
        ("features", rows),
        ("scores", scores[0] + scores[1]),
        ("summary", summary),
    ]:
        save(args.out.with_suffix(f".{label}.csv"), items, list(items[0]))
    for r in summary:
        print(
            r["family"],
            r["mode"],
            r["fallback"],
            r["quarters"],
            *[round(r[k], 5) for k in ("fit", "cv", "dev", "dev_worst")],
        )


if __name__ == "__main__":
    main()
