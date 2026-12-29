# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


"""Forecast at logged decisions from the last fully committed groups of the same role."""

import argparse
import itertools
from pathlib import Path
from statistics import mean

import numpy as np

from causal import previous
from step_fit import OVERHEAD, POWERS, RATIOS, examples, steps
from tables import save

ALPHA = (0.125, 0.25, 0.5, 1.0)
LOCAL = ("local", 0, 0, 0, 0)
FIELDS = ("arm", "alpha", "weight", "power", "overhead")


def aggregate(ds, rows):
    return np.add.reduceat(
        np.where(ds.tier[:, None] == np.arange(4), rows[:, None], 0), ds.index
    )


def role_history(linked, log_ratio):
    n = len(linked)
    if log_ratio.shape != (n, 4) or np.any(np.isinf(log_ratio)):
        raise ValueError("invalid history")
    state = np.full((len(ALPHA), 4), np.nan)
    output = np.empty((n, len(ALPHA), 4))
    a = np.array(ALPHA)[:, None]
    for i, current in enumerate(log_ratio):
        if not linked[i]:
            state.fill(np.nan)
        output[i] = state
        update = np.where(np.isnan(state), current, state + a * (current - state))
        state = np.where(np.isnan(current), state, update)
    return output


def groups(ds, linked, power, h):
    y = ds.actual.astype(float)
    local = ds.local.astype(float)
    if power:
        proxy = np.maximum(0, ds.probe.astype(float) - h) * ds.x**power
        use = (proxy > 0) & (y > h)
    else:
        proxy = local
        use = np.ones_like(y, dtype=bool)
    numerator = aggregate(ds, np.where(use, y - h, 0))
    denom = aggregate(ds, np.where(use, proxy, 0))
    with np.errstate(divide="ignore", invalid="ignore"):
        factors = np.exp(role_history(linked, np.log(numerator / denom)))
    index = np.repeat(np.arange(len(ds.index)), np.diff(np.r_[ds.index, len(y)]))
    for j, a in enumerate(ALPHA):
        fit = factors[index, j, ds.tier]
        valid = linked[index] & np.isfinite(fit) & (proxy > 0)
        guess = np.where(valid, h + proxy * fit, local)
        limited = np.clip(guess / local, 0.5, 2.0)
        for w in RATIOS:
            prediction = ds.sum(local * (1.0 + w * (limited - 1.0)))
            if np.any(~np.isfinite(prediction)) or np.any(prediction <= 0):
                raise ValueError("invalid price")
            yield ("scale" if power else "feedback", a, w, power, h), prediction


def evaluate(ds):
    if not np.isin(ds.tier, np.arange(4)).all() or not all(
        np.isfinite(a).all() for a in (ds.probe, ds.x, ds.actual, ds.local)
    ):
        raise ValueError("invalid observations")
    if np.any(ds.probe < 0) or np.any(ds.local <= 0) or np.any(ds.actual <= 0):
        raise ValueError("invalid bit count")
    linked = previous(ds)
    yield LOCAL, ds.sl.astype(float)
    yield from groups(ds, linked, 0, 0)
    for power, h in itertools.product(POWERS, OVERHEAD):
        yield from groups(ds, linked, power, h)


def trial(rule):
    return dict(zip(FIELDS, rule, strict=True))


def select(cal):
    if len(cal.names) < 3:
        raise ValueError("need three independent calibration titles")
    fits = {r: cal.summary(out) for r, out in evaluate(cal)}
    rows = []
    winners = {}
    for family in ("local", "feedback", "scale", "all"):
        pool = [r for r in fits if family in ("all", r[0])]
        selected = min(pool, key=lambda r: fits[r]["mae"])
        held = []
        for excluded in cal.names:

            def loss(rule, title=excluded):
                return mean(
                    s["mae"] for t, s in fits[rule]["titles"].items() if t != title
                )

            best = min(pool, key=loss)
            stats = fits[best]["titles"][excluded]
            held.append(stats)
            rows.append(
                {"family": family, "excluded": excluded, **trial(best), **stats}
            )
        winners[family] = (
            selected,
            fits[selected]["mae"],
            mean(v["mae"] for v in held),
            mean(v["bias"] for v in held),
        )
    return rows, winners


def report(cal, dev):
    if set(cal.names) & set(dev.names):
        raise ValueError("overlapping titles")
    folds, winners = select(cal)
    chosen = {v[0] for v in winners.values()}
    studied = {
        rule: dev.summary(pred) for rule, pred in evaluate(dev) if rule in chosen
    }
    base = studied[LOCAL]
    rows = []
    titles = []
    for family, (rule, fit, cv, bias) in winners.items():
        out = studied[rule]
        failed = [k for k in ("mae", "bias", "worst") if abs(out[k]) > abs(base[k])]
        rows.append(
            {
                "family": family,
                **trial(rule),
                "fit": fit,
                "cv": cv,
                "cv_bias": bias,
                **{k: out[k] for k in ("mae", "bias", "p95", "worst", "groups")},
                "worse": " ".join(failed),
                "improved": sum(
                    v["mae"] < base["titles"][name]["mae"]
                    for name, v in out["titles"].items()
                ),
            }
        )
        for name, stats in out["titles"].items():
            titles.append({"family": family, **trial(rule), "title": name, **stats})
    return {"summary": rows, "titles": titles, "folds": folds}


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
        raise ValueError("incomplete histories")
    for ds in [training, test]:
        print(ds.names, len(ds.sy), int(previous(ds).sum()))
    result = report(training, test)
    for key, rows in result.items():
        save(args.out.with_suffix(f".{key}.csv"), rows, list(rows[0]))
    for row in result["summary"]:
        print(row["family"], row["mae"], row["bias"], row["worst"], row["worse"])


if __name__ == "__main__":
    main()
