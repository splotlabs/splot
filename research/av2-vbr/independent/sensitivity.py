# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Independent common-quality and common-rate arithmetic. Standard library only."""

import bisect
import math
from itertools import pairwise


def hermite(x, y):
    """Monotone Hermite curve for strictly increasing samples, returning value and slope."""
    widths = [v - u for u, v in pairwise(x)]
    slope = [(v - u) / h for h, (u, v) in zip(widths, pairwise(y), strict=True)]

    def end(a, b, h, k):
        return max(0.0, a + (a - b) * h / (h + k))

    tangent = [end(*slope[:2], *widths[:2])]
    for i, (h, k) in enumerate(pairwise(widths)):
        inverse = (h + 2 * k) / slope[i] + (2 * h + k) / slope[i + 1]
        tangent.append(3 * (h + k) / inverse)
    tangent.append(end(slope[-1], slope[-2], widths[-1], widths[-2]))

    def evaluate(z):
        k = min(len(x) - 2, bisect.bisect_right(x, z) - 1)
        u = (z - x[k]) / widths[k]
        left, right = tangent[k : k + 2]
        a = left + right - 2 * slope[k]
        b = slope[k] - left - a
        value = y[k] + widths[k] * u * (left + u * (b + u * a))
        return value, left + u * (2 * b + 3 * a * u)

    return evaluate


def cubic(x, y):
    """Fit one cubic by projection onto discrete orthogonal polynomials over these knots."""
    scale = 2 / (x[-1] - x[0])
    nodes = [(v - x[0]) * scale - 1 for v in x]
    basis = []
    fit = [0.0] * 4
    for degree in range(4):
        coeff = [float(i == degree) for i in range(4)]
        values = [t**degree for t in nodes]
        for poly, vec in basis:
            factor = dot(vec, values)
            coeff = [a - factor * b for a, b in zip(coeff, poly, strict=True)]
            values = [a - factor * b for a, b in zip(values, vec, strict=True)]
        norm = math.hypot(*values)
        if not norm:
            raise ValueError("singular cubic fit")
        poly, vec = [v / norm for v in coeff], [v / norm for v in values]
        basis.append((poly, vec))
        amp = dot(vec, y)
        fit = [a + amp * b for a, b in zip(fit, poly, strict=True)]

    def evaluate(z):
        t = (z - x[0]) * scale - 1
        a, b, c, d = fit
        return a + t * (b + t * (c + t * d)), scale * (b + t * (2 * c + 3 * t * d))

    return evaluate


def dot(a, b):
    return math.fsum(x * y for x, y in zip(a, b, strict=True))


def turning_points(a, b, c):
    """Roots of the local derivative a*u^2 + b*u + c in a normalized segment."""
    if a == 0:
        return [] if b == 0 else [-c / b]
    d = b * b - 4 * a * c
    if d < 0:
        return []
    q = -0.5 * (b + math.copysign(math.sqrt(d), b))
    return [] if not q else [q / a, c / q]


def integral(first, second, knots):
    """Simpson's rule is exact after splitting the common interval at every knot."""
    pieces, gaps, minimum_slope = [], [], math.inf
    for low, high in pairwise(knots):
        width = high - low
        samples = []
        for fn in (first, second):
            (left, m), (middle, _), (right, n) = [fn(t) for t in (low, low + width / 2, high)]
            secant = (right - left) / width
            a = 3 * (m + n - 2 * secant)
            b = n - m - a
            minimum_slope = min(minimum_slope, m, n)
            if a > 0 and -2 * a < b < 0:
                minimum_slope = min(minimum_slope, m - b * b / (4 * a))
            samples.append((left, middle, right, a, b, m))
        start, mid, end, a, b, c = [v - u for u, v in zip(*samples, strict=True)]
        pieces.append(width * (start + 4 * mid + end) / 6)
        gaps.extend((start, end))
        for t in turning_points(a, b, c):
            if 0 < t < 1:
                gaps.append(start + width * t * (c + t * (b / 2 + t * a / 3)))
    percent = 100 * math.expm1(math.fsum(pieces) / (knots[-1] - knots[0]))
    return percent, min(gaps) < -1e-10 and max(gaps) > 1e-10, minimum_slope < -1e-10


def overlap(x, y):
    lo, hi = max(x[0], y[0]), min(x[-1], y[-1])
    if hi <= lo:
        raise ValueError("disjoint or zero-width interval")
    return sorted(t for t in set(x).union(y) if lo <= t <= hi)


def bd_rate(anchor, trial, metric="xpsnr_y"):
    """Percent change in rate at shared quality. A negative result saves bits."""
    curves = []
    for arm in (anchor, trial):
        x = [float(p[metric]) for p in arm]
        y = [float(p["actual_kbps"]) for p in arm]
        if len(arm) < 4 or not all(map(math.isfinite, x + y)) or min(y) <= 0:
            raise ValueError("incomplete or nonfinite curve")
        if any(b <= a for data in (x, y) for a, b in pairwise(data)):
            raise ValueError("duplicate or nonmonotone curve")
        curves.append((x, list(map(math.log, y))))
    knots = overlap(curves[0][0], curves[1][0])
    lo, hi = knots[0], knots[-1]
    coverage = (hi - lo) / (max(x[-1] for x, _ in curves) - min(x[0] for x, _ in curves))
    if coverage < 0.5:
        raise ValueError("insufficient common quality")
    p, crossing, _ = integral(*(hermite(x, y) for x, y in curves), knots)
    c, cubic_crossing, down = integral(*(cubic(x, y) for x, y in curves), knots)
    return {
        "lo": lo,
        "hi": hi,
        "coverage": coverage,
        "pchip": p,
        "cubic": c,
        "crossing": crossing,
        "cubic_crossing": cubic_crossing,
        "cubic_turnback": down,
        "sign_conflict": p * c < -1e-10,
        "densify": crossing or cubic_crossing or down or abs(p) < 1 or abs(p - c) > 0.5,
        "largest_gap": max(b - a for a, b in pairwise(knots)) / (hi - lo),
    }


def interpolate(grid, values, rate):
    """Interpolate scalar observations linearly against log delivered payload."""
    i = bisect.bisect_left(grid, rate)
    if i < len(grid) and grid[i] == rate:
        return values[i]
    if i == 0 or i == len(grid):
        raise ValueError("extrapolation")
    low, high = map(math.log, grid[i - 1 : i + 1])
    u = (math.log(rate) - low) / (high - low)
    return values[i - 1] + u * (values[i] - values[i - 1])


def packet_ratios(anchor, trial):
    """Common-rate ratios attain their extrema at knots for positive linear segments."""
    grids = [[int(p["payload_bits"]) for p in arm] for arm in (anchor, trial)]
    if any(not grid or grid[0] <= 0 or any(a >= b for a, b in pairwise(grid)) for grid in grids):
        raise ValueError("bad payload ladder")
    knots = overlap(*grids)
    result = {"common_knots": len(knots), "exact_knots": len(set(grids[0]).intersection(grids[1]))}
    for metric, name in (("peak_bits", "peak_ratio"), ("p95_bits", "packet95_ratio")):
        a, b = ([int(p[metric]) for p in arm] for arm in (anchor, trial))
        if min(a + b) <= 0:
            raise ValueError("bad packet size")
        result["same_target_" + name] = max(y / x for x, y in zip(a, b, strict=True))
        result["common_" + name] = max(
            interpolate(grids[1], b, t) / interpolate(grids[0], a, t) for t in knots
        )
    return result
