# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


"""Audit the trial's closed-group prices and every per-display grant."""

import math
import re
from fractions import Fraction

MAX = 2**64 - 1
CAP = 1 << 40


def error_units(mode, db):
    if mode == "time":
        return 1
    if mode != "error":
        raise ValueError("unexpected group estimator")
    if db == math.inf:
        return 0
    if not math.isfinite(db) or db < 0:
        return MAX
    whole, part = divmod(math.floor(min(120, db) * 4 + 0.5), 24)
    return (48 - part) * 2 ** (20 - whole)


def weights(first, mode, stderr):
    values = [r["bits"] for r in first]
    costs = {}
    report = []
    for line in stderr.splitlines():
        if line.startswith("group-error "):
            found = re.fullmatch(r"group-error display=(\d+) y=(\S+) units=(\d+)", line)
            if not found:
                raise ValueError("invalid error observation")
            display, value, units = found.groups()
            i = int(display)
            if (
                i >= len(values)
                or i in costs
                or error_units(mode, float(value)) != int(units)
            ):
                raise ValueError("misplaced or incorrect error")
            costs[i] = int(units)
        elif line.startswith(("group-price ", "group-value ")):
            report.append(line)
    if [r["display"] for r in first] != list(range(len(first))):
        raise ValueError("missing display identity")
    coded = {r["display"] for r in first if r["kind"] != "Display"}
    if costs.keys() != coded:
        raise ValueError("missing or duplicate coded picture")
    keys = [r["display"] for r in first if r["kind"] == "Key"]
    active = (
        len(keys) >= 2
        and keys[0] == 0
        and all(first[k]["flags"] & 512 for k in keys)
        and all(values)
        and MAX not in costs.values()
        and len(costs) == len(first)
    )
    estimates = []
    out = list(values)
    if active:
        for i, start in enumerate(keys):
            stop = keys[i + 1] if i + 1 < len(keys) else len(first)
            total = sum(costs[k] for k in range(start, stop))
            block = values[start:stop]
            scale = math.isqrt(int(Fraction(total << 48, sum(block))))
            if total > MAX or not scale or scale * max(block) > MAX:
                active = False
                break
            out[start:stop] = [scale * v for v in block]
            estimates.append(f"group-price start={start} end={stop} factor={scale}")
    expected = (
        estimates[::-1] + ["group-value applied=true"]
        if active
        else ["group-value applied=false"]
    )
    if report != expected:
        raise ValueError(
            f"group coefficient or fallback mismatch {report[:3]} / {expected[:3]}"
        )
    return out if active else values


def grants(first, final, meta, stderr):
    policy = meta["experiment"]
    if set(policy) != {"SPLOT_RND_GROUP"}:
        raise ValueError("isolated group study required")
    mass = weights(first, policy["SPLOT_RND_GROUP"], stderr)
    mean = max(1, min(CAP, int(meta["target_kbps"] * 1000 / Fraction(meta["fps"]))))
    total = sum(mass)
    if total == 0 or len(mass) != len(final):
        raise ValueError("missing first-pass signal")
    for j, (d, b) in enumerate(zip(final, mass, strict=True)):
        if d["display"] != j:
            raise ValueError("display identity mismatch")
        if d["kind"] != "Display" and d["grant"] != min(
            CAP, len(mass) * mean * b // total
        ):
            raise ValueError(f"incorrect group grant for display {j}")
