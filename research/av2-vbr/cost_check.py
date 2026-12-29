# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


"""Check portable cloud timing tables offline. Raw scores and host receipts remain separate."""

import csv
import math
import sys
from collections import Counter, defaultdict
from pathlib import Path
from statistics import median

METRICS = ("wall_s", "cpu_s", "peak_kib")
DIAG = ("first_packet_s", "p99_packet_interval_s", "drain_s")
ORDER = [
    (str(i), side)
    for i in range(5)
    for side in (("b", "a") if i in (2, 4) else ("a", "b"))
]


def number(value):
    v = float(value)
    if not math.isfinite(v) or v < 0:
        raise ValueError(f"invalid sample {value}")
    return v


def equal(value, expected):
    if not math.isclose(number(value), expected, rel_tol=1e-12):
        raise ValueError(f"reported {value}, recomputed {expected}")


def summarize(rows, a, b):
    if [(d["order"], d["side"]) for d in rows] != ORDER:
        raise ValueError("unbalanced times")
    data = defaultdict(list)
    for row in rows:
        arm, ivf = a if row["side"] == "a" else b
        if row["point"] != arm or row["ivf_sha256"] != ivf:
            raise ValueError("trial does not reproduce score")
        for key in METRICS:
            value = number(row[key])
            if not value:
                raise ValueError("empty sample")
            if row["order"] != "0":
                data[key, row["side"]].append(value)
    ratios = {}
    noise = 0.0
    for key in METRICS:
        x = data[key, "a"]
        y = data[key, "b"]
        paired = [r / l for l, r in zip(x, y, strict=True)]
        average = median(y) / median(x)
        if key != "peak_kib":
            noise = max(noise, abs(average - 1), median(abs(v - 1) for v in paired))
        for label, value in (
            ("a", median(x)),
            ("b", median(y)),
            ("ratio", average),
            ("paired", median(paired)),
        ):
            ratios[label + "_" + key] = value
    return ratios, noise


def verify_pair(row, raw, a, b):
    aa = row["aa_noise"].split()
    if not 1 <= len(aa) <= 3 or len(aa) != int(row["batches"]):
        raise ValueError("incorrect number of batches")
    failures = 0
    status = "blocked"
    for i, value in enumerate(aa):
        check = raw.pop((str(i), "aa"), [])
        _, noise = summarize(check, a, a)
        equal(value, noise)
        if noise > 0.03 + 1e-12:
            failures += 1
            if any(d["faults"] != "A/A noise exceeds 3%" for d in check):
                raise ValueError("review non-noise exclusions using host receipts")
            continue
        if i + 1 != len(aa):
            raise ValueError("trial continued after clean batch")
        test = raw.pop((str(i), "ab"), [])
        if any(d["faults"] for d in check + test):
            raise ValueError("review failed batch using host receipts")
        summary, _ = summarize(test, a, b)
        for key, actual in summary.items():
            equal(row[key], actual)
        ok = all(
            abs(summary[s + "_" + k] - 1) <= 0.05 + 1e-12
            for s in ("paired", "ratio")
            for k in METRICS[:2]
        )
        status = "costs within 5%" if ok else "unmatched"
    if status == "blocked" and (
        len(aa) != 3
        or any(row[s + "_" + k] for s in ("a", "b", "paired", "ratio") for k in METRICS)
    ):
        raise ValueError("premature block or invented speed")
    if row["faults"].split() != (["A/A", "noise", "exceeds", "3%"] * failures):
        raise ValueError("inconsistent batch exclusions")
    if raw or status != row["status"]:
        raise ValueError("unreported trials or incorrect verdict")
    return status


def verify_split(rows, passes):
    if [r["trial"] for r in rows] != [
        "warmup",
        "trial-1",
        "trial-2",
        "trial-3",
        "median",
    ]:
        raise ValueError("missing split trial")
    if len({r["runtime_simd"] for r in rows}) != 1:
        raise ValueError("different SIMD")
    for field in DIAG + (
        "pass1_wall_s",
        "pass1_cpu_s",
        "pass2_wall_s",
        "pass2_cpu_s",
        "process_cpu_s",
        "process_wall_s",
    ):
        values = [number(d[field]) for d in rows[:-1]]
        if field.startswith("pass1_") and passes == 1:
            if any(values):
                raise ValueError("one pass charged twice")
        elif not all(values):
            raise ValueError("empty diagnostic")
        equal(rows[-1][field], median(values[1:]))


def verify(base):
    def read(kind):
        with Path(str(base) + "." + kind + ".csv").open(newline="") as src:
            return list(csv.DictReader(src))

    scores = {}
    splits = defaultdict(list)
    for obs in read("split"):
        splits[obs["study"], obs["arm"]].append(obs)
    for scored in read("points"):
        k = scored["study"], scored["arm"]
        verify_split(splits.pop(k, []), int(scored["passes"]))
        scores[k] = (scored["arm"], scored["ivf_sha256"])

    def key(d):
        return d["study"], d["control"], d["trial"]

    batches = defaultdict(lambda: defaultdict(list))
    for raw in read("trials"):
        batches[key(raw)][raw["batch"], raw["phase"]].append(raw)
    verdicts = Counter()
    seen = set()
    for pair in read("pairs"):
        k = s, a, b = key(pair)
        status = verify_pair(pair, batches.pop(k, {}), scores[s, a], scores[s, b])
        verdicts[status] += 1
        seen.update(((s, a), (s, b)))
    if not scores or batches or splits or set(scores) != seen:
        raise ValueError("incomplete coverage")
    return verdicts


if __name__ == "__main__":
    for prefix in sys.argv[1:]:
        print(prefix, verify(prefix))
