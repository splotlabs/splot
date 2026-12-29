# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Cross-fit the decision to use a full-resolution P10 probe on the first input frame."""

import argparse
import json
import math
from collections import defaultdict
from pathlib import Path
from statistics import mean

import confidence
from tables import save

FIELDS = ("gradient", "curvature", "contrast", "edge_loss", "curvature_loss")
HALF = ("half", 0, 0)
FULL = ("full", 0, 0)


def features(first):
    if first["display"] or first["depth"] not in (8, 10):
        raise ValueError("need a first display at supported depth")

    def get(label, key):
        n = first[label + "_n"]
        value = first[label + "_" + key]
        if n <= 0 or value < 0:
            raise ValueError("invalid edge sample")
        scale = 1 if key == "hi" else 1 << (first["depth"] - 8)
        return value / (n * scale)

    gradient, curvature, contrast = (get("raw", k) for k in ("d", "c", "hi"))
    return {
        "gradient": gradient,
        "curvature": curvature,
        "contrast": contrast,
        "edge_loss": abs(contrast - get("scaled", "hi")),
        "curvature_loss": abs(curvature - get("scaled", "c")),
    }


def grouped(rows, key):
    groups = defaultdict(list)
    for row in rows:
        groups[row[key]].append(row)
    if not groups:
        raise ValueError("empty split")
    return groups


def side(row, rule):
    signal, _, threshold = rule
    if signal in ("half", "full"):
        return signal
    return "full" if row[signal] > threshold else "half"


def evaluate(rows, rule):
    groups = list(grouped(rows, "title").values())

    def macro(field):
        return mean(
            mean(field(r, side(r, rule)) for r in variants) for variants in groups
        )

    return {
        "signal": rule[0],
        "quantile": rule[1],
        "threshold": rule[2],
        "selected": macro(lambda r, s: int(s == "full")),
        "tv8": macro(lambda r, s: r[s + "_tv8"]),
        "tv_plan": macro(lambda r, s: r[s + "_tv_plan"]),
    }


def fit(rows):
    if any(r["split"] != "cal" for r in rows):
        raise ValueError("only calibration titles may set thresholds")
    titles = grouped(rows, "title")
    arms = [HALF]
    for name in FIELDS:
        values = sorted(mean(r[name] for r in group) for group in titles.values())
        for q in (0.5, 0.75):
            arms.append((name, q, values[math.ceil(q * len(values)) - 1]))
    costs = []
    for arm in arms:
        summary = evaluate(rows, arm)
        if summary["selected"] <= 0.5:
            costs.append((summary["tv8"], summary["selected"], arms.index(arm), arm))
    return min(costs)[-1]


def validate(cal, dev):
    held = grouped(cal, "title")
    if (
        len(held) < 3
        or set(held) & set(grouped(dev, "title"))
        or any(r["split"] != "dev" for r in dev)
    ):
        raise ValueError("invalid title separation")
    model = fit(cal)
    summaries = []
    for label, rows in (("cal", cal), ("dev", dev)):
        for policy, trial in (("half", HALF), ("full", FULL), ("selected", model)):
            summaries.append(
                {"split": label, "policy": policy, **evaluate(rows, trial)}
            )
    for title, rows in held.items():
        subset = [r for r in cal if r["title"] != title]
        for policy, trial in (("half", HALF), ("selected", fit(subset))):
            summaries.append(
                {"split": "omit-" + title, "policy": policy, **evaluate(rows, trial)}
            )
    return summaries, model


def paired(half, full):
    if not half or len(half) != len(full):
        raise ValueError("missing scale")
    common = (
        "title",
        "id",
        "split",
        "display",
        "depth",
        "label",
        "label_display",
        "group",
        "raw_n",
        "raw_d",
        "raw_c",
        "raw_hi",
    )
    for h, f in zip(half, full, strict=True):
        if any(h[k] != f[k] for k in common):
            raise ValueError("different source or final label")
    first = half[0]
    row = {field: first[field] for field in ("title", "id", "split", "depth")}
    row.update(features(first))
    for scale, values in (("half", half), ("full", full)):
        stream = confidence.Stream(values)
        errors = stream.scores(confidence.normalized(stream.probe))
        for name, value in errors.items():
            row[scale + "_" + name] = value
    return row


def join(root, split):
    scales = {}
    paths = {}
    for size in ("half", "full"):
        path = root / ("detail-" + split + "-" + size)
        options = confidence.EXPECT | {
            "SPLOT_RND_PRESET": "10",
            "SPLOT_RND_SCALE": size,
        }
        scales[size] = grouped(confidence.collect(path, split, options), "id")
        paths[size] = path
    if scales["half"].keys() != scales["full"].keys():
        raise ValueError("incomplete scale comparison")
    out = []
    for key in sorted(scales["half"]):
        scores = [
            json.loads((paths[s] / key / "scored.json").read_text()) for s in paths
        ]
        fields = ("input_sha256", "exe_sha256", "ivf_sha256", "raw_sha256")
        if any(scores[0][name] != scores[1][name] for name in fields):
            raise ValueError("final output or encoder differs")
        item = paired(scales["half"][key], scales["full"][key])
        item.update({name: scores[0][name] for name in fields})
        out.append(item)
    return out


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    train, check = (join(args.root, split) for split in ("cal", "dev"))
    summary, selected = validate(train, check)
    records = [dict(r, choice=side(r, selected)) for r in train + check]
    for suffix, entries in (("summary", summary), ("titles", records)):
        path = args.output.with_suffix("." + suffix + ".csv")
        if path.exists():
            raise ValueError("refusing to overwrite an existing report")
        save(path, entries, list(entries[0]))
    print(*summary[:6], sep="\n")
