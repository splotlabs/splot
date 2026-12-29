# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Counterfactual transfers across a closed key. Multiple donor encodes, no speed claim."""

import argparse
import itertools
import json
import math
from fractions import Fraction
from hashlib import sha256
from pathlib import Path

import campaign
import pilot
from measure import digest, ivf, rate_metrics, read_csv, temporal, verify_input
from tables import save

RATES = (250, 500, 1000, 2000)
DENSE = (250, 354, 500, 707, 1000, 1414, 2000)
BASE = "118106b4c17b1cf9e760915d5e746fa1f3bab331d81a4b08c3e221df1ce99684"
CUT = 120
LENGTH = 130
METRICS = ("xpsnr_y", "xpsnr_u", "xpsnr_v")


def distortion(values):
    if not values or not all(math.isfinite(v) for v in values):
        raise ValueError("nonfinite or missing frame")
    return math.fsum(10.0 ** (-v / 20) for v in values)


def pooled(values):
    return -20 * math.log10(distortion(values) / len(values))


def read_scores(path):
    rows = read_csv(path)
    if [q["kind"] for q in rows] != ["frame"] * LENGTH + ["video"] or any(
        int(row["index"]) != i for i, row in enumerate(rows)
    ):
        raise ValueError("invalid index or sample count")
    return [{k: float(v) for k, v in q.items() if k not in ("index", "kind")} for q in rows[:-1]]


def charges(path, row):
    bits, pts = ivf(path, LENGTH, Fraction(row["fps"]), (row["width"], row["height"]))
    if json.loads((path.parent / "packets.json").read_text()) != {"bits": bits, "pts": pts}:
        raise ValueError("incorrect packet receipt")
    if row["keys"] != [0, CUT] or row["hidden_keys"] or sum(bits) != row["payload_bits"]:
        raise ValueError("unverified group boundary or bit count")
    return bits


def donor(folder, title, rate):
    path = folder / f"{title}-auto-p8-r{rate}-2p-k120-t1"
    m = json.loads((path / "scored.json").read_text())
    fixed = {
        "title_id": title,
        "split": "dev",
        "engine": "splot",
        "input_sha256": pilot.CAMERA[title],
        "target_kbps": rate,
        "threads": 1,
        "preset": 8,
        "keyint": 120,
        "passes": 2,
        "frames": LENGTH,
        "content": "auto",
        "experiment": {},
        "extra": [],
        "trace": False,
        "exe_sha256": BASE,
    }
    if any(m[k] != v for k, v in fixed.items()):
        raise ValueError(f"{path} wrong donor")
    source = Path(m["source"])
    verify_input(source, m["input_sha256"])
    if any(m[k] != v for k, v in campaign.y4m(source).items()):
        raise ValueError("input metadata mismatch")
    stream = path / "out.ivf"
    verify_input(stream, m["ivf_sha256"])
    bits = charges(stream, m)
    scores = read_scores(path / "scores.stdout")
    for field in METRICS:
        if abs(m[field] - pooled([v[field] for v in scores])) > 1e-8:
            raise ValueError("pooled metric mismatch")
    blob = stream.read_bytes()
    at = int.from_bytes(blob[6:8], "little")
    last = at + 12 * CUT + sum(bits[:CUT]) // 8
    return m, bits, scores, blob[:at], blob[at:last], blob[last:]


def joined(a, b):
    if a[3] != b[3] or any(
        a[0][k] != b[0][k]
        for k in (
            "input_sha256",
            "fps",
            "depth",
            "width",
            "height",
            "keys",
            "scorer_sha256",
            "frame_score_sha256",
            "avmdec_sha256",
            "exe_sha256",
        )
    ):
        raise ValueError("incompatible group donors")
    bits = a[1][:CUT] + b[1][CUT:]
    scores = a[2][:CUT] + b[2][CUT:]
    blob = a[3] + a[4] + b[5]
    return bits, scores, blob


def diagnostic(a, b):
    bits, scores, blob = joined(a, b)
    m = a[0]
    fps = Fraction(m["fps"])
    rate, other = m["target_kbps"], b[0]["target_kbps"]
    row = {
        "title": m["title_id"],
        "prefix_rate": rate,
        "tail_rate": other,
        "prefix_sha256": m["ivf_sha256"],
        "tail_sha256": b[0]["ivf_sha256"],
        "ivf_sha256": sha256(blob).hexdigest(),
        "prefix_bits": sum(bits[:CUT]),
        "tail_bits": sum(bits[CUT:]),
        "prefix_y": pooled([q["xpsnr_y"] for q in scores[:CUT]]),
        "tail_y": pooled([q["xpsnr_y"] for q in scores[CUT:]]),
        **{k: pooled([q[k] for q in scores]) for k in METRICS},
    }
    row["xpsnr_611"] = sum(row[k] * w for k, w in zip(METRICS, (6, 1, 1), strict=True)) / 8
    rate_data = rate_metrics(bits, fps, rate)
    for k in ("actual_kbps", "payload_bits", "peak_bits", "p95_bits"):
        row[k] = rate_data[k]
    row["error_vs_prefix_pct"] = rate_data["error_pct"]
    row.update(temporal([q["xpsnr_y"] for q in scores], fps))
    row["anchor_peak_ratio"] = row["peak_bits"] / m["peak_bits"]
    row["anchor_worst_delta"] = row["worst_s_y"] - m["worst_s_y"]
    return row


def residual(anchor, row):
    import numpy as np
    from scipy.interpolate import PchipInterpolator

    rates = np.log([p["actual_kbps"] for p in anchor])
    if len(rates) not in (4, 7) or not np.all(np.diff(rates) > 0):
        raise ValueError("expected ordered rate grid")
    x = math.log(row["actual_kbps"])
    if x < rates[0] - 1e-13 or x > rates[-1] + 1e-13:
        return {"support": "outside"}
    x = min(max(rates[0], x), rates[-1])
    result = {"support": "within"}
    for k in ("xpsnr_y", "xpsnr_611"):
        points = [p[k] for p in anchor]
        if not np.all(np.diff(points) > 0):
            raise ValueError("nonmonotone quality")
        y = PchipInterpolator(rates, points, extrapolate=False)(x)
        z = np.polynomial.Polynomial.fit(rates, points, deg=3)(x)
        result["delta_" + k] = float(row[k] - y)
        result["cubic_" + k] = float(row[k] - z)
        if len(rates) == 7:
            result["linear_" + k] = float(row[k] - np.interp(x, rates, points))
    if len(rates) == 7:
        for k in ("worst_s_y", "last_s_y", "p95_jump_y", "peak_bits", "p95_bits"):
            points = [p[k] for p in anchor]
            if not all(map(math.isfinite, [row[k], *points])):
                raise ValueError("nonfinite temporal score")
            value = float(np.interp(x, rates, points))
            if k.endswith("_bits"):
                if value <= 0:
                    raise ValueError("zero packet size")
                result["ratio_" + k] = row[k] / value
            else:
                result["delta_" + k] = row[k] - value
    return result


def cost(rows, i):
    a, b, c = rows[i - 1 : i + 2]
    result = {"title": b["title"], "rate": b["prefix_rate"]}
    for name, n in (("prefix", CUT), ("tail", LENGTH - CUT)):

        def gain(lo, hi, name=name, n=n):
            delta = hi[name + "_bits"] - lo[name + "_bits"]
            if delta <= 0:
                return None
            return n * (10 ** (-lo[name + "_y"] / 20) - 10 ** (-hi[name + "_y"] / 20)) / delta

        for key, lo, hi in (("left", a, b), ("right", b, c), ("central", a, c)):
            result[name + "_" + key] = gain(lo, hi)
    for key in ("left", "right", "central"):
        first, last = result["prefix_" + key], result["tail_" + key]
        result[key + "_ratio"] = last / first if last is not None and first and first > 0 else None
    return result


def planes(path):
    with path.open("rb") as f:
        m = campaign.header(f)
        w, h = m["width"], m["height"]
        size = (w * h + 2 * ((w + 1) // 2) * ((h + 1) // 2)) * (2 if m["depth"] > 8 else 1)
        result = []
        for _ in range(LENGTH):
            if f.readline(4096).split()[:1] != [b"FRAME"]:
                raise ValueError("invalid Y4M frame")
            data = f.read(size)
            if len(data) != size:
                raise ValueError("missing samples")
            result.append(sha256(data).hexdigest())
        if f.read(1):
            raise ValueError("extra samples")
    return result


def verify(dest, a, b, row, checks):
    path = dest / f"{row['title']}-{row['prefix_rate']}-{row['tail_rate']}"
    bits, scores, blob = joined(a, b)
    receipt = path / "verification.json"
    if not path.exists():
        path.mkdir()
        (path / "out.ivf").write_bytes(blob)
        verify = campaign.score(path, Path(a[0]["source"]), a[0], dict(pilot.TOOLS, keep_y4m=True))
        display = planes(path / "reference.y4m")
        (path / "reference.y4m").unlink()
        campaign.write_json(receipt, dict(verify, display=display))
    rec = json.loads(receipt.read_text())
    verify_input(path / "out.ivf", row["ivf_sha256"])
    if (
        any(row[k] != rec[k] for k in ("payload_bits", "ivf_sha256", "peak_bits", "p95_bits"))
        or any(rec[k] != a[0][k] for k in ("scorer_sha256", "frame_score_sha256", "avmdec_sha256"))
        or any(
            abs(row[k] - rec[k]) > 1e-8
            for k in (*METRICS, "xpsnr_611", "actual_kbps", "worst_s_y", "last_s_y")
        )
        or read_scores(path / "scores.stdout") != scores
        or charges(
            path / "out.ivf", dict(rec, fps=a[0]["fps"], width=a[0]["width"], height=a[0]["height"])
        )
        != bits
        or [int(v["bytes"]) * 8 for v in read_csv(path / "reference.csv")] != bits
    ):
        raise ValueError(f"{path} score or charge mismatch")
    left, right = row["prefix_rate"], row["tail_rate"]
    if left == right:
        if rec["raw_sha256"] != a[0]["raw_sha256"] or row["ivf_sha256"] != a[0]["ivf_sha256"]:
            raise ValueError("diagonal identity mismatch")
        checks[left] = rec["display"]
    if rec["display"] != checks[left][:CUT] + checks[right][CUT:]:
        raise ValueError("donor display mismatch")
    row["raw_sha256"] = rec["raw_sha256"]
    row["verification_sha256"] = digest(receipt)


def run(root, output, screen, dense=False):
    rows, gains = [], []
    rates = DENSE if dense else RATES
    for name in ("FourPeople", "Bayshore", "BlueSky"):
        sources = [donor(root, name, k) for k in rates]
        baseline = [diagnostic(a, a) for a in sources]
        gains.extend(cost(baseline, i) for i in range(1, len(rates) - 1))
        checks = {}
        for a, b in sorted(itertools.product(sources, repeat=2), key=lambda p: p[0] is not p[1]):
            point = diagnostic(a, b)
            point.update(residual(baseline, point))
            if not screen:
                verify(output, a, b, point, checks)
            rows.append(point)
        print(name, len(rows), "points", "simulated" if screen else "verified", flush=True)
    suffix = "preview" if screen else "verified"
    if dense:
        suffix += "-dense"
    save(output / (suffix + ".csv"), rows, list(rows[0]))
    save(output / (suffix + "-gains.csv"), gains, list(gains[0]))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("output", type=Path)
    cli.add_argument("--dense", action="store_true", help="compare all seven donor rates")
    cli.add_argument(
        "--screen",
        action="store_true",
        help="only calculate reconstructed curves, without decoding",
    )
    args = cli.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    run(args.root, args.output, args.screen, args.dense)
