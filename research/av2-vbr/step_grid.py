# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


"""Check monotonic step pricing on mixed, clipped offsets outside timed batches."""

import argparse
from pathlib import Path

import numpy as np

from step_fit import OVERHEAD, POWERS, RATIOS, Samples, blend, steps
from tables import save


def first_fit(ordered):
    if not np.all(np.isfinite(ordered)) or np.any(ordered <= 0):
        raise ValueError("invalid cost")
    if np.any(np.diff(ordered) > 0):
        raise ValueError("non-monotone costs")
    prices, first = np.unique(ordered, return_index=True)
    lo = np.zeros_like(first)
    hi = np.full_like(first, len(ordered) - 1)
    while np.any(lo < hi):
        mid = (lo + hi) // 2
        fits = ordered[mid] <= prices
        hi = np.where(fits, mid, hi)
        lo = np.where(fits, lo, mid + 1)
    if np.any(first != lo):
        raise ValueError("search skipped a fitting qindex")
    return len(first)


def sample(steps, probe, h):
    # A missing picture and header-only pictures must retain their local quote.
    offsets = (-48, 0, 7, 24, 48, -12, 12)
    sizes = (0, h, max(h - 1, 0), h + 1, 2**64 - 1, 66_000, 1)
    top = len(steps) - 1
    rows = []
    for base in range(1, top + 49):
        for j, (offset, bits) in enumerate(zip(offsets, sizes, strict=True)):
            q = min(top, max(1, base + offset))
            ref = min(top, max(1, probe - offset))
            local = 1 + round(1_000_000 / steps[q])
            rows.append(
                (
                    "check",
                    "group",
                    base,
                    len(offsets),
                    1,
                    local,
                    float(bits),
                    steps[ref] / steps[q],
                    j % 4,
                    True,
                )
            )
    return Samples(rows)


def sweep(table, probes=None):
    rows = []
    for depth, last in ((8, 255), (10, 303)):
        ac = [None] + [table[depth, q] for q in range(1, last + 1)]
        for overhead in OVERHEAD:
            group_count = checks = distinct = plateaus = 0
            maximum = 0
            qs = range(1, last + 1) if probes is None else probes
            for probe in qs:
                if not 1 <= probe <= last:
                    raise ValueError("lossless or out-of-range probe")
                ds = sample(ac, probe, overhead)
                for power in POWERS:
                    rule = {
                        "h": overhead,
                        "exponent": power,
                        "division": "tier",
                        "pooled": 1,
                        "scale": [0.125, 0.5, 2, 8],
                    }
                    raw = ds.predict(rule)
                    for w in (0.0, *RATIOS):
                        cost = blend(ds.sl, raw, w)
                        n = first_fit(cost)
                        group_count += 1
                        distinct += n
                        checks += len(cost)
                        plateaus += len(cost) - n
                        maximum = max(maximum, float(np.max(cost)))
            rows.append(
                {
                    "depth": depth,
                    "h": overhead,
                    "probe_count": len(qs),
                    "curves": group_count,
                    "estimates": checks,
                    "prices": distinct,
                    "ties": plateaus,
                    "max_float": maximum,
                }
            )
    return rows


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("table", type=Path)
    p.add_argument("out", type=Path)
    args = p.parse_args()
    rows = sweep(steps(args.table))
    save(args.out, rows, list(rows[0]))
    for k in ("curves", "estimates", "prices", "ties"):
        print(k, sum(r[k] for r in rows))
