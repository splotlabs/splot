# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Causal replay of bounded rate corrections, measured at the encoder's original decisions."""

import argparse
import itertools
from pathlib import Path
from statistics import mean

import numpy as np

from step_fit import examples, steps
from tables import save

LIMIT = np.log(2.0)
BASE = ("local", 0, 0, 0)
RULES = [
    BASE,
    *[
        ("feedback", a, b, 0)
        for a, b in itertools.product((0.125, 0.25, 0.5, 1.0), (0.25, 0.5, 1.0))
    ],
]
RULES.extend(
    itertools.product(
        ("surprise", "calibrated"), (0.125, 0.25, 0.5, 1.0), (0.25, 0.5, 1.0), (0.5, 1.0, 1.5)
    )
)


def previous(ds):
    pos = ds.index
    valid = np.logical_and.reduceat((ds.tier != 0) & ds.match & (ds.probe > 0), pos)
    same = ds.ids[pos][1:] == ds.ids[pos][:-1]
    next_group = ds.g[pos][1:] == ds.g[pos][:-1] + ds.n[pos][:-1]
    if (same & (ds.g[pos][1:] < ds.g[pos][:-1] + ds.n[pos][:-1])).any():
        raise ValueError("overlapping or unordered groups")
    if len(set(ds.ids)) != 1 + int((~same).sum()):
        raise ValueError("interleaved streams")
    return np.r_[False, same & next_group & valid[1:] & valid[:-1]]


def history(values, linked, alpha, initial):
    out = np.full(len(values), np.nan)
    for i in np.flatnonzero(linked):
        old = out[i - 1]
        if np.isnan(old):
            if initial is None:
                out[i] = values[i - 1]
                continue
            old = initial
        out[i] = old + alpha * (values[i - 1] - old)
    return out


def evaluate(ds):
    # A pass-two estimate at a frame uses only the local and probe quotes at its own q
    # and residuals up to the last fully committed group. No estimates are fed back.
    linked = previous(ds)
    lengths = np.diff(np.r_[ds.index, len(ds.rows)])
    yield BASE, ds.sl.copy()
    for rule in RULES[1:]:
        kind, a, b, e = rule
        if kind == "feedback":
            error = np.clip(np.log(ds.sy / ds.sl), -LIMIT, LIMIT)
            offset = history(error, linked, a, 0.0)
            estimate = ds.sl * np.exp(b * np.nan_to_num(offset))
        else:
            proxy = np.maximum(ds.probe * ds.x**e, 1)
            ref = ds.sy if kind == "calibrated" else ds.sl
            ratio = np.log(ref / ds.sum(proxy))
            offset = np.repeat(history(ratio, linked, a, None), lengths)
            diff = np.where(np.isnan(offset), 0.0, np.log(proxy / ds.local) + offset)
            estimate = ds.sum(ds.local * np.exp(b * np.clip(diff, -LIMIT, LIMIT)))
        if np.any(~np.isfinite(estimate)) or np.any(estimate <= 0):
            raise ValueError("invalid causal estimate")
        yield rule, estimate


def report(cal, dev):
    if set(cal.names) & set(dev.names) or len(cal.names) < 3:
        raise ValueError("independent titles required")
    entries = []
    trials = {}
    names = ("arm", "alpha", "weight", "power")
    for ds, split in [(cal, "cal"), (dev, "dev")]:
        for rule, pred in evaluate(ds):
            result = ds.summary(pred)
            trials[split, rule] = result
            for title, stats in result["titles"].items():
                entries.append(
                    {"split": split, **dict(zip(names, rule, strict=True)), "title": title, **stats}
                )
    rows = []
    for group in ("local", "feedback", "surprise", "calibrated", "all"):
        pool = [r for r in RULES if group == "all" or r[0] == group]
        best = min(pool, key=lambda r: trials["cal", r]["mae"])
        held = []
        for t in cal.names:

            def fit(rule, excluded=t):
                return mean(
                    s["mae"] for k, s in trials["cal", rule]["titles"].items() if k != excluded
                )

            chosen = min(pool, key=fit)
            held.append(trials["cal", chosen]["titles"][t])
        val = trials["dev", best]
        rows.append(
            {
                "family": group,
                **dict(zip(names, best, strict=True)),
                "fit": trials["cal", best]["mae"],
                "cv": mean(h["mae"] for h in held),
                "cv_bias": mean(h["bias"] for h in held),
                **{k: val[k] for k in ("mae", "bias", "p95", "worst")},
                "improved": sum(
                    s["mae"] < trials["dev", BASE]["titles"][t]["mae"]
                    for t, s in val["titles"].items()
                ),
            }
        )
    return rows, entries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("steps", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--cal", type=Path, nargs="+", required=True)
    parser.add_argument("--dev", type=Path, nargs="+", required=True)
    args = parser.parse_args()
    table = steps(args.steps)
    training, skip = examples(args.cal, table, "cal")
    test, drop = examples(args.dev, table, "dev")
    if skip or drop:
        raise ValueError("check recodes and exclusions before comparing histories")
    for ds in [training, test]:
        print(ds.names, len(ds.sy), previous(ds).sum())
    summary, all_rows = report(training, test)
    for label, rows in [("titles", all_rows), ("summary", summary)]:
        save(args.out.with_suffix(f".{label}.csv"), rows, list(rows[0]))
    for row in summary:
        print(
            row["family"],
            row["arm"],
            *[round(row[k], 6) for k in ("fit", "cv", "mae", "bias", "p95", "worst", "improved")],
        )


if __name__ == "__main__":
    main()
