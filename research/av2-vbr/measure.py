# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Offline measurements for Splot #3208. Independent of encoder statistics."""

import csv
import itertools
import math
import statistics
import struct
from fractions import Fraction
from hashlib import sha256
from pathlib import Path


def digest(path):
    h = sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_input(path, expected):
    actual = digest(path)
    if actual != expected:
        raise ValueError(f"{path}: input SHA-256 {actual}, expected {expected}")
    return actual


def split_check(rows):
    by_id, by_digest = {}, {}
    for row in rows:
        for field in ("title_id", "input_sha256", "split"):
            if not row.get(field):
                raise ValueError(f"missing {field}")
        for key, names in (("title_id", by_id), ("input_sha256", by_digest)):
            ident = row[key].casefold()
            if names.setdefault(ident, row["split"]) != row["split"]:
                raise ValueError(f"leaked {key} {ident} between splits")


def percent_order(values, p):
    if not values or not 0 < p <= 1:
        raise ValueError("invalid percentile request")
    return sorted(values)[math.ceil(p * len(values)) - 1]


def ivf(path, frames, fps, size=None, sequential=True, implicit=False):
    """Splot CLI timestamps are sequential. Other callers can use independent display counts."""
    if frames < 1 or fps <= 0:
        raise ValueError("invalid input duration")
    length = Path(path).stat().st_size
    with Path(path).open("rb") as stream:
        header = stream.read(32)
        if len(header) != 32:
            raise ValueError("short IVF header")
        sig, version, offset, fourcc, w, h, num, den, declared, _ = struct.unpack(
            "<4sHH4sHHIIII", header
        )
        if (sig, version, fourcc) != (b"DKIF", 0, b"AV02") or not 32 <= offset <= length:
            raise ValueError("invalid IVF header")
        if not w or not h or (size and tuple(size) != (w, h)):
            raise ValueError(f"unexpected coded size {w}x{h}")
        if num == 0 or den == 0 or Fraction(num, den) != fps:
            raise ValueError(f"cadence {num}/{den} differs from {fps}")
        stream.seek(offset)
        bits, timestamps = [], []
        while stream.tell() < length:
            packet = stream.read(12)
            if len(packet) != 12:
                raise ValueError("short IVF packet header")
            count, pts = struct.unpack("<IQ", packet)
            if not 0 < count <= length - stream.tell():
                raise ValueError(f"invalid packet size at {len(bits)}")
            if sequential and pts != len(bits):
                raise ValueError(f"unexpected CLI PTS {pts} at {len(bits)}")
            bits.append(count * 8)
            timestamps.append(pts)
            stream.seek(count, 1)
    if declared not in (0, len(bits)) and not (implicit and declared == frames):
        raise ValueError(f"declared {declared} records, found {len(bits)}")
    if implicit and (sequential or not 1 <= len(bits) <= frames):
        raise ValueError("invalid implicit output count")
    if not implicit and len(bits) != frames:
        raise ValueError(f"got {len(bits)} packets, expected {frames}")
    if (length - offset - 12 * len(bits)) * 8 != sum(bits):
        raise ValueError("framing arithmetic mismatch")
    return bits, timestamps


def rate_metrics(bits, fps, kbps, displayed=None):
    count = len(bits) if displayed is None else displayed
    if not bits or kbps <= 0 or fps <= 0 or count <= 0:
        raise ValueError("rate requires a positive duration and target")
    duration = Fraction(count, 1) / fps
    actual = sum(bits) / (1000 * duration)
    error = 100 * (actual / kbps - 1)
    return {
        "packets": len(bits),
        "frames": count,
        "fps": str(fps),
        "duration_s": str(duration),
        "payload_bits": sum(bits),
        "actual_kbps": float(actual),
        "error_pct": float(error),
        "abs_error_pct": float(abs(error)),
        "peak_bits": max(bits),
        "p95_bits": percent_order(bits, 0.95),
        "budget_pct": {
            n: float(sum(bits[:n]) / (10 * duration * kbps))
            for n in (9, 22, 24, 48, 72, 96)
            if n <= len(bits)
        },
    }


def temporal(quality, fps):
    if not quality or fps <= 0:
        raise ValueError("temporal score requires frames and cadence")
    if not all(map(math.isfinite, quality)):
        return {"temporal_exclusion": "non-finite display-frame quality"}
    n = min(len(quality), math.ceil(fps))
    total = sum(quality[:n])
    worst = (total / n, 0)
    for i, current in enumerate(quality[n:]):
        total += current - quality[i]
        worst = min(worst, (total / n, i + 1))
    jumps = [abs(b - a) for a, b in itertools.pairwise(quality)]
    return {
        "worst_s_y": worst[0],
        "worst_at": worst[1],
        "last_s_y": total / n,
        "p95_jump_y": percent_order(jumps, 0.95) if jumps else 0,
        "std_y": statistics.pstdev(quality),
    }


def check_pairs(left, right, fields=("input_sha256", "frames", "fps", "keyint", "keys")):
    def index(rows):
        out = {}
        for row in rows:
            rate = int(row["target_kbps"])
            if rate <= 0 or rate in out:
                raise ValueError(f"invalid or duplicate target {rate}")
            out[rate] = row
        return out

    a, b = index(left), index(right)
    if a.keys() != b.keys() or not a:
        raise ValueError(f"unpaired rates {sorted(a.keys() ^ b.keys())}")
    first = a[min(a)]
    optional = {"scorer_sha256", "width", "height", "depth", "title_id"}
    identity = set(fields) | {
        k for k in optional if any(k in r for r in itertools.chain(a.values(), b.values()))
    }
    for rate in a:
        for field in sorted(identity):
            if (
                field not in first
                or first[field] is None
                or first[field] == ""
                or field not in a[rate]
                or field not in b[rate]
                or first[field] != a[rate][field]
                or first[field] != b[rate][field]
            ):
                raise ValueError(f"{field} mismatch at {rate}")
    return tuple([points[k] for k in sorted(points)] for points in (a, b))


def bd(left, right, metric="xpsnr_y", min_coverage=0.5):
    """Integrate log achieved kb/s against common decoded quality. Negative saves bits."""
    import numpy as np
    from scipy.interpolate import PchipInterpolator

    if len(left) < 4 or len(right) < 4:
        raise ValueError("fewer than four operating points")

    def curve(rows):
        x = np.array([float(row[metric]) for row in rows])
        y = np.array([float(row["actual_kbps"]) for row in rows])
        if not (np.all(np.isfinite(x)) and np.all(np.isfinite(y)) and np.all(y > 0)):
            raise ValueError("nonfinite quality or invalid achieved rate")
        if not (np.all(np.diff(x) > 0) and np.all(np.diff(y) > 0)):
            raise ValueError("nonmonotone quality or achieved rate")
        return x, np.log(y)

    a, b = curve(left), curve(right)
    lo, hi = max(a[0][0], b[0][0]), min(a[0][-1], b[0][-1])
    if hi <= lo:
        raise ValueError("no common quality interval")
    coverage = (hi - lo) / (max(a[0][-1], b[0][-1]) - min(a[0][0], b[0][0]))
    if coverage < min_coverage:
        raise ValueError(f"insufficient common quality range {coverage:.3f}")
    pa, pb = (PchipInterpolator(x, y, extrapolate=False) for x, y in (a, b))
    fa, fb = (np.polynomial.Polynomial.fit(x, y, 3) for x, y in (a, b))
    ca, cb = fa.integ(), fb.integ()

    def pct(d):
        return 100 * math.expm1(d / (hi - lo))

    p = pct(pb.integrate(lo, hi) - pa.integrate(lo, hi))
    c = pct((cb(hi) - cb(lo)) - (ca(hi) - ca(lo)))
    bounds = sorted({lo, hi, *(x for x in [*a[0], *b[0]] if lo < x < hi)})
    tests = bounds.copy()
    # The derivative difference is quadratic between any adjacent pair of knots.
    for l, h in itertools.pairwise(bounds):
        pts = np.linspace(l, h, 3)
        f = np.polynomial.Polynomial.fit(pts, pb.derivative()(pts) - pa.derivative()(pts), 2)
        tests.extend(float(x.real) for x in f.roots() if x.imag == 0 and l < x.real < h)
    gap = pb(tests) - pa(tests)
    cross = bool(np.min(gap) < -1e-10 and np.max(gap) > 1e-10)

    def extrema(poly):
        x = [lo, hi]
        x.extend(float(t.real) for t in poly.deriv().roots() if t.imag == 0 and lo < t.real < hi)
        values = poly(np.array(x))
        return min(values), max(values)

    mind, maxd = extrema(fb.convert(domain=[lo, hi]) - fa.convert(domain=[lo, hi]))
    cubic_crossing = bool(mind < -1e-10 and maxd > 1e-10)
    turnback = any(extrema(poly.deriv())[0] < -1e-10 for poly in (fa, fb))
    return {
        "pchip": p,
        "cubic": c,
        "lo": float(lo),
        "hi": float(hi),
        "coverage": float(coverage),
        "crossing": cross,
        "cubic_crossing": cubic_crossing,
        "cubic_turnback": turnback,
        "sign_conflict": bool(p * c < -1e-10),
        "densify": cross or cubic_crossing or turnback or abs(p) < 1 or abs(p - c) > 0.5,
    }


def read_csv(path):
    with Path(path).open(newline="") as stream:
        return list(csv.DictReader(stream))


def add_weighted(row):
    y, u, v = (float(row[f"xpsnr_{c}"]) for c in "yuv")
    return {**row, "xpsnr_611": (6 * y + u + v) / 8}
