# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Calibrate on complete titles and test fixed-confidence rate forecasts on admitted groups."""

import argparse
import itertools
import json
import math
from pathlib import Path

import numpy as np

from campaign import write_json
from measure import digest, read_csv
from tables import save
from traces import load

CAL = {"pan", "fade", "still-scroll", "dark-grain", "ParkJoy", "SparksElevator"}
DIVISIONS = ("pooled", "type", "tier")
POWERS = (0.5, 1.0, 1.5, 2.0)
OVERHEAD = (0, 64, 256, 512)
RATIOS = (0.25, 0.5, 1.0)
COLUMNS = (
    "title",
    "id",
    "group",
    "length",
    "bits",
    "local",
    "probe",
    "fit",
    "match",
    "weight",
    "error",
    "bias",
)


def steps(file):
    rows = read_csv(file)
    result = {}
    for entry in rows:
        key = depth, _ = int(entry["depth"]), int(entry["qindex"])
        value = float(entry["normalized"])
        if key in result or value <= 0 or value != int(entry["ac"]) / (1 << (depth - 8)):
            raise ValueError("invalid step table")
        result[key] = value
    for d, limit in [(8, 255), (10, 303)]:
        array = [result[d, k] for k in range(1, limit + 1)]
        if sorted(array) != array or not all(map(math.isfinite, array)):
            raise ValueError("non-monotone quantizers")
    if result[8, 128] != result[10, 176]:
        raise ValueError("unequal depth pivot")
    return result


def examples(roots, table, split):
    rows, skipped, seen = [], [], set()
    cases = set()
    for path in sorted(p for root in roots for p in root.glob("*/scored.json")):
        m = json.loads(path.read_text())
        title = m["title_id"]
        id_ = m["id"]
        if m["split"] != split or (title in CAL) != (split == "cal") or split not in ("dev", "cal"):
            raise ValueError(f"{title} outside requested split")
        if id_ in seen or m["ivf_sha256"] != digest(path.parent / "out.ivf"):
            raise ValueError(f"unverified or duplicate stream {id_}")
        seen.add(id_)
        if split == "cal":
            case = (title, m["depth"], m["target_kbps"])
            if case in cases or m["threads"] != 1 or m["preset"] != 8:
                raise ValueError(f"duplicate or uncontrolled calibration case {case}")
            cases.add(case)
        if not m.get("trace") or m["experiment"].get("SPLOT_RND_SCALE", "half") not in (
            "half",
            "16",
        ):
            raise ValueError("separate other probe scales")
        a, b = load(path.parent)
        for group, values in itertools.groupby(zip(a, b, strict=True), key=lambda p: p[1]["group"]):
            batch = list(values)
            coded = [(u, v) for u, v in batch if v["kind"] != "Display"]
            reason = None
            if not coded:
                reason = "no coded pictures"
            elif any(v["attempts"] != 1 or v["q"] != v["clamped"] for _, v in coded):
                reason = "recoded or changed q"
            elif any(v["predicted"] <= 0 or v["q"] <= 0 for _, v in coded):
                reason = "no positive local prediction or step"
            if reason:
                skipped.append({"title": title, "id": id_, "group": group, "reason": reason})
                continue
            for u, v in coded:
                depth = m["depth"]
                valid = u["kind"] != "Display" and u["q"] and u["bits"] > 0
                ratio = table[depth, u["q"]] / table[depth, v["q"]] if valid else 1.0
                tier = 0 if u["kind"] == "Key" else min(3, u["layer"] + 1)
                rows.append(
                    (
                        title,
                        id_,
                        group,
                        len(batch),
                        v["bits"],
                        v["predicted"],
                        u["bits"] if valid else 0,
                        ratio,
                        tier,
                        not (v["role_diff"] or v["ref_diff"] or v["anchor_diff"]),
                    )
                )
    if split == "cal":
        required = set(
            itertools.product(CAL - {"ParkJoy", "SparksElevator"}, (8, 10), (48, 96, 192, 384))
        )
        if not required.issubset(cases):
            raise ValueError(f"incomplete calibration {required - cases}")
    if not rows:
        raise ValueError("no groups with a comparable local quote")
    return Samples(rows), skipped


class Samples:
    def __init__(self, rows):
        self.rows = rows
        (
            self.title,
            self.ids,
            self.g,
            self.n,
            self.actual,
            self.local,
            self.probe,
            self.x,
            self.tier,
            self.match,
        ) = (np.asarray(a) for a in zip(*rows, strict=True))
        self.names = sorted(set(self.title.tolist()))
        self.index = np.flatnonzero(
            np.r_[True, (self.ids[1:] != self.ids[:-1]) | (self.g[1:] != self.g[:-1])]
        )
        self.labels = self.title[self.index]
        self.sy = self.sum(self.actual)
        self.sl = self.sum(self.local)
        self.match_group = np.logical_and.reduceat(self.match, self.index)
        if np.any(self.sy <= 0) or np.any(self.sl <= 0) or np.any(self.x <= 0):
            raise ValueError("nonpositive training data")

    def sum(self, a):
        return np.add.reduceat(a, self.index)

    def category(self, grouping):
        if grouping == "type":
            return (self.tier > 0).astype(int)
        if grouping == "tier":
            return self.tier
        if grouping != "pooled":
            raise ValueError(grouping)
        return np.zeros_like(self.tier)

    def train(self, keep, h, e, division):
        used = keep & (self.probe > h) & (self.actual > h)
        z = (
            np.log(np.maximum(1, self.actual - h))
            - np.log(np.maximum(1, self.probe - h))
            - e * np.log(self.x)
        )
        classes = self.category(division)

        def learn(mask):
            means = [
                np.mean(z[group])
                for name in self.names
                if (group := (self.title == name) & mask).any()
            ]
            return math.exp(float(np.mean(means))) if len(means) >= 2 else None

        global_k = learn(used)
        coeff = [learn(used & (classes == j)) or global_k for j in range(4)]
        return {"h": h, "exponent": e, "division": division, "scale": coeff, "pooled": global_k}

    def predict(self, rule):
        if rule is None or rule["pooled"] is None:
            return self.sl.astype(float)
        h = rule["h"]
        k = np.take(rule["scale"], self.category(rule["division"]))
        raw = h + k * np.maximum(0, self.probe - h) * self.x ** rule["exponent"]
        out = self.sum(np.where(self.probe > h, raw, self.local))
        if not (np.all(np.isfinite(out)) and np.all(out > 0)):
            raise ValueError("nonfinite prediction")
        return out

    def summary(self, estimate):
        logs = np.log(estimate / self.sy)
        by_title = {}
        for name in self.names:
            a = logs[self.labels == name]
            by_title[name] = {
                "n": len(a),
                "mae": float(np.mean(np.abs(a))),
                "bias": float(np.mean(a)),
                "p95": float(np.quantile(np.abs(a), 0.95, method="inverted_cdf")),
                "worst": float(np.max(np.abs(a))),
            }
        result = {
            k: float(np.mean([v[k] for v in by_title.values()])) for k in ("mae", "bias", "p95")
        }
        result.update(titles=by_title, groups=len(logs), worst=float(np.max(np.abs(logs))))
        return result

    def groups(self, probe, estimate, w):
        for j, i in enumerate(self.index):
            err = math.log(estimate[j] / self.sy[j])
            yield dict(
                zip(
                    COLUMNS,
                    [
                        self.title[i],
                        self.ids[i],
                        self.g[i],
                        self.n[i],
                        self.sy[j],
                        self.sl[j],
                        probe[j],
                        estimate[j],
                        self.match_group[j],
                        w,
                        abs(err),
                        err,
                    ],
                    strict=True,
                )
            )


def blend(local, step, w):
    if not 0 <= w <= 1:
        raise ValueError("confidence outside closed interval")
    return step * w + local * (1 - w)


def train(ds):
    if len(ds.names) < 3:
        raise ValueError("too few titles to leave a title out")
    records = []
    baseline = ds.summary(ds.sl)
    records.append(dict(h=0, exponent=1.0, division="pooled", weight=0.0, **baseline))
    for h, e, div in itertools.product(OVERHEAD, POWERS, DIVISIONS):
        cv = np.full(len(ds.sy), np.nan)
        for name in ds.names:
            excluded = ds.labels == name
            rule = ds.train(ds.title != name, h, e, div)
            cv[excluded] = ds.predict(rule)[excluded]
        for w in RATIOS:
            rec = ds.summary(blend(ds.sl, cv, w))
            records.append(dict(h=h, exponent=e, division=div, weight=w, **rec))
    records.sort(key=lambda r: r["mae"])
    return refit(ds, records[0]), records


def refit(ds, chosen):
    rule = ds.train(
        np.ones(len(ds.rows), dtype=bool), chosen["h"], chosen["exponent"], chosen["division"]
    )
    rule["weight"] = chosen["weight"]
    return rule


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("steps", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--cal", type=Path, nargs="+", required=True)
    parser.add_argument("--dev", type=Path, nargs="*")
    args = parser.parse_args()
    table = steps(args.steps)
    training, skip = examples(args.cal, table, "cal")
    rule, rank = train(training)
    other = next(r for r in rank if r["weight"])
    challenge = refit(training, other)
    summary = {
        "training_titles": training.names,
        "training_exclusions": skip,
        "local": training.summary(training.sl),
        "cv": rank[0],
        "fitted": rule,
        "nonzero_cv": other,
        "nonzero_fit": challenge,
        "steps_sha256": digest(args.steps),
    }
    print(
        "cal",
        len(training.sy),
        "excluded",
        len(skip),
        "local",
        summary["local"]["mae"],
        "best",
        rank[0]["mae"],
        rule,
    )
    out = args.out
    out.mkdir(parents=True, exist_ok=False)
    save(
        out / "ranking.csv",
        rank,
        ["h", "exponent", "division", "weight", "mae", "bias", "p95", "worst", "groups"],
    )
    if args.dev:
        dev, drop = examples(args.dev, table, "dev")
        if set(dev.names) & set(training.names):
            raise ValueError("split overlap")
        prediction = dev.predict(rule)
        scores = blend(dev.sl, prediction, rule["weight"])
        stronger = dev.predict(challenge)
        mixed = blend(dev.sl, stronger, challenge["weight"])
        save(out / "nonzero.csv", list(dev.groups(stronger, mixed, challenge["weight"])), COLUMNS)
        summary.update(
            development_titles=dev.names,
            development_exclusions=drop,
            control=dev.summary(dev.sl),
            validation=dev.summary(scores),
            nonzero_validation=dev.summary(mixed),
        )
        print(
            "dev",
            len(dev.sy),
            "excluded",
            len(drop),
            "local",
            summary["control"]["mae"],
            "fit",
            summary["validation"]["mae"],
        )
        save(out / "groups.csv", list(dev.groups(prediction, scores, rule["weight"])), COLUMNS)
    write_json(out / "selection.json", summary)


if __name__ == "__main__":
    main()
