# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Recompute the qualification vetoes. A clean report still requires independent review."""

import argparse
import collections
import json
import math
import re
import statistics
import sys
from fractions import Fraction
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str((ROOT if (ROOT / "timing").is_dir() else ROOT.parent) / "timing"))

import audit
import fronts
import frozen
import latency
import native
from native import load

import ablation
import attempts
import measure
import report

GATES = ("xpsnr_y", "xpsnr_611", "ssimulacra2", "cvvdp")
DELAYS = ("first_packet_s", "p99_packet_interval_s", "drain_s")
SOURCE = ("input_sha256", "ivf_sha256", "raw_sha256", "frames", "fps", "depth")


def joined(data, row, fields):
    if any(row[k] != data[k] for k in fields):
        raise ValueError(f"{row['point']}: mismatched evidence")


def extra(folder, row):
    values = {}
    path = folder / "perception.json"
    if path.exists():
        observed = load(path)
        joined(observed, row, SOURCE)
        for key in ("ms_ssim", "ssimulacra2", "cvvdp"):
            if key in observed:
                if type(observed[key]) not in (int, float) or not math.isfinite(observed[key]):
                    raise ValueError("nonfinite independent metric")
                values[key] = observed[key]
        if "ssimulacra2" in values:
            if observed["stride"] != 2 or observed["sample_start"] != 0:
                raise ValueError("unexpected sampling")
            data = measure.read_csv(folder / "ssimulacra2.csv")
            if (
                data[-1]["kind"] != "video"
                or int(data[-1]["index"]) != row["frames"]
                or [int(p["index"]) for p in data[:-1]] != list(range(0, row["frames"], 2))
            ):
                raise ValueError("incomplete SSIMULACRA2 samples")
            mean = statistics.fmean(float(p["ssimulacra2"]) for p in data[:-1])
            for recorded in (float(data[-1]["ssimulacra2"]), values["ssimulacra2"]):
                if not math.isclose(recorded, mean, abs_tol=1e-8):
                    raise ValueError("SSIMULACRA2 aggregation")
            values["ssimulacra2_sha256"] = observed["ssimulacra2_sha256"]
            if not re.fullmatch("[a-f0-9]{64}", values["ssimulacra2_sha256"]):
                raise ValueError("unknown SSIMULACRA2 scorer")
        if "ms_ssim" in values:
            mean = observed["ms_ssim_mean"]
            if not 0 <= mean < 1 or not math.isclose(-10 * math.log10(1 - mean), values["ms_ssim"]):
                raise ValueError("invalid MS-SSIM")
        if "cvvdp" in values and (
            observed["display"] != "standard_fhd"
            or observed["resize"] != "bilinear"
            or observed["geometry_h_w_f"] != [1080, 1920, row["frames"]]
            or observed["cvvdp_version"] != "0.5.8"
            or observed["torch"].split("+")[0] != "2.16.0"
        ):
            raise ValueError("mismatched viewing model")
        values["perception_sha256"] = measure.digest(path)
    return values


def replay(folder, row, job, tools):
    measure.verify_input(folder / "scored.json", row["scored_sha256"])
    data = load(folder / "scored.json")
    joined(data, row, native.KEYS + native.OUTPUT)
    if any(data.get(k) != v for k, v in (job | tools).items()):
        raise ValueError("score differs from frozen instruction")
    if (
        row["point"] != folder.name
        or job.get("suite", job["split"]) != row["suite"]
        or any(job[k] != row[k] for k in ("setting", "class"))
    ):
        raise ValueError("point assignment changed")
    native.check_job(data)
    if data.get("saturated") or data["immediate"] + data["implicit"] != data["frames"]:
        raise ValueError("saturated or incomplete decode")
    fps = Fraction(data["fps"])
    stream = folder / "out.ivf"
    measure.verify_input(stream, row["ivf_sha256"])
    splot = job["engine"] == "splot"
    bits, pts = measure.ivf(
        stream,
        data["frames"],
        fps,
        (data["width"], data["height"]),
        sequential=splot,
        implicit=not splot,
    )
    rates = measure.rate_metrics(bits, fps, data["target_kbps"], data["frames"])
    joined(
        rates,
        row,
        (
            "payload_bits",
            "actual_kbps",
            "error_pct",
            "abs_error_pct",
            "packets",
            "peak_bits",
            "p95_bits",
        ),
    )
    native.verify_quality(folder, data, bits, pts)
    supplemental = extra(folder, row)
    if splot:
        if (folder / "retries.json").exists():
            record = attempts.replay(folder, job, row)
            if load(folder / "retries.json") != record:
                raise ValueError("invalid retry summary")
            supplemental.update(record)
        diagnostic = folder / "latency.json"
        sample = load(diagnostic) if diagnostic.exists() else None
        if sample and sample != latency.replay(folder, job, data):
            raise ValueError("diagnostic measurements changed")
        if fronts.diagnostic(data, sample) != (row["diagnostic"], row["diagnostic_gaps"]):
            raise ValueError("invalid diagnostic summary")
    return supplemental


def check_rate(row):
    bits = row["payload_bits"]
    if type(bits) is not int or bits <= 0 or bits % 8:
        raise ValueError("invalid payload")
    actual = Fraction(row["fps"]) * bits / (1000 * row["frames"])
    error = 100 * (actual / row["target_kbps"] - 1)
    if (float(actual), float(error), float(abs(error))) != (
        row["actual_kbps"],
        row["error_pct"],
        row["abs_error_pct"],
    ):
        raise ValueError("incorrect payload or duration")


def limits(pair):
    a, b = pair["a"], pair["b"]
    reasons = list(pair.get("gaps", []))
    for row in (a, b):
        check_rate(row)
        if row["diagnostic_gaps"]:
            reasons.append([row["point"], row["diagnostic_gaps"]])
        if row["engine"] == "splot":
            if "retries" not in row:
                reasons.append([row["point"], "missing retry evidence"])
            elif row["max_retries"] > 3:
                reasons.append([row["point"], "retry limit"])
    if "retries" in a and "retries" in b and b["retries"] > a["retries"]:
        reasons.append("more retries")
    if a.get("ssimulacra2_sha256") != b.get("ssimulacra2_sha256"):
        reasons.append("SSIMULACRA2 scorer mismatch")
    if not pair["matched_time"] or not report.within_cost(a, b):
        reasons.append("unmatched cost")
    if b["peak_kib"] > a["peak_kib"] * 1.02:
        reasons.append("memory")
    for field in DELAYS:
        x, y = (row["diagnostic"].get(field) for row in (a, b))
        if not (fronts.positive(x) and fronts.positive(y) and y <= 1.1 * x):
            reasons.append(field)
    return reasons


def temporal(bursts):
    reasons = [name for name in ("burst_invalid", "temporal_invalid") if name in bursts]
    for name, direction, limit in (
        ("peak_ratio", 1, 1.20),
        ("packet95_ratio", 1, 1.20),
        ("worst_s_y", -1, 0.5),
        ("last_s_y", -1, 0.5),
        ("p95_jump_y", 1, 0.5),
    ):
        value = bursts.get("common_" + name)
        if value is None or not math.isfinite(value) or direction * value > limit + 1e-12:
            reasons.append(name)
    return reasons


def curve(pairs):
    a, b = measure.check_pairs(
        [p["a"] for p in pairs], [p["b"] for p in pairs], native.KEYS + ("class", "suite")
    )
    results = report.rd_pair(a, b, match_work=True)
    bursts = ablation.bursts(a, b)
    vetoes = temporal(bursts)
    for pair in pairs:
        failures = limits(pair)
        if failures:
            vetoes.append([pair["b"]["target_kbps"], failures])
    for key, values in results["metrics"].items():
        if "invalid" in values:
            vetoes.append([key, values["invalid"]])
    if results["midpoints"]:
        vetoes.append(["additional rates required", results["midpoints"]])
    if len(pairs) == 7:
        results["original"] = report.rd_pair(a[::2], b[::2], match_work=True)
    elif len(pairs) != 4:
        raise ValueError("incomplete comparison ladder")
    return {
        **results,
        "class": a[0]["class"],
        "title_id": a[0]["title_id"],
        "suite": a[0]["suite"],
        "bursts": bursts,
        "vetoes": vetoes,
    }


def accuracy(rows):
    if any(Fraction(r["frames"]) / Fraction(r["fps"]) < 30 for r in rows):
        raise ValueError("short title in long-title accuracy")
    summary = report.errors(rows)
    summary["vetoes"] = [
        k for k, limit in (("median_abs", 1), ("p95_abs", 3)) if summary[k] >= limit
    ]
    if summary["outliers"]:
        summary["vetoes"].append("review all absolute errors above 5%")
    return summary


def summarize(pairs, roster):
    groups = collections.defaultdict(list)
    for pair in pairs:
        groups[pair["b"]["title_id"]].append(pair)
    rows = [curve(entries) for entries in groups.values()]
    primary = [row for row in rows if row["suite"] == "main"]
    classes = frozen.manifest.CLASSES
    pooled = (
        {metric: report.pooled(primary, metric, classes, roster=roster) for metric in GATES}
        if primary
        else {}
    )
    vetoes = report.quality_gate(pooled)
    if {r["title_id"]: r["class"] for r in primary} != roster:
        vetoes.append("incomplete primary roster")
    if len({p[s].get("ssimulacra2_sha256") for p in pairs for s in "ab"}) != 1:
        vetoes.append("SSIMULACRA2 scorer varies")
    vetoes.extend([r["title_id"], r["vetoes"]] for r in rows if r["vetoes"])
    rates = {}
    for suite in ("main", "long"):
        subset = [p for p in pairs if p["b"]["suite"] == suite]
        if subset:
            rates[suite] = {s: accuracy([p[s] for p in subset]) for s in "ab"}
            if rates[suite]["b"]["vetoes"]:
                vetoes.append([suite, rates[suite]["b"]["vetoes"]])
    return {"titles": rows, "rates": rates, "summary": pooled, "vetoes": vetoes}


def direction(a, b, candidate):
    return (
        (a["engine"], a["source_sha"], a["passes"]) == ("splot", frozen.BASE, 2)
        and (b["engine"], b["source_sha"], b["passes"]) == ("splot", candidate, 2)
        and a["preset"] == b["preset"]
    )


def reduce_host(plan, jobs, pairs):
    groups = collections.defaultdict(list)
    roster = {j["title_id"]: j["class"] for j in jobs.values() if j["suite"] == "main"}
    titles = {j["title_id"] for j in jobs.values()}
    controls = set()
    for pair in pairs:
        a, b = pair["a"], pair["b"]
        key = (a["setting"], b["setting"])
        groups[key].append(pair)
        if direction(a, b, plan["candidate_sha"]):
            left, right = [jobs[n] for n in pair["names"]]
            if any(
                left.get(k) != right.get(k)
                for k in ("extra", "content", "analysis_preset", "fixed_keys")
            ):
                raise ValueError("different primary constraints")
            controls.add(key)
    if not controls:
        raise ValueError("missing same-preset stock two-pass comparison or reversed sign")
    tables = []
    vetoes = []
    for key, subset in groups.items():
        results = summarize(subset, roster)
        if {p["b"]["title_id"] for p in subset} != titles:
            results["vetoes"].append("incomplete title set")
        if key in controls:
            if not all(direction(p["a"], p["b"], plan["candidate_sha"]) for p in subset):
                raise ValueError("inconsistent comparison direction")
            if results["vetoes"]:
                vetoes.append(key)
        tables.append(dict(settings=key, primary=key in controls, **results))
    return {"host": plan["host"], "budget": plan["budget"], "comparisons": tables, "vetoes": vetoes}


def replay_timing(folder, pair, jobs, rows, info):
    seen = set()
    for i, recorded in enumerate(pair["attempts"]):
        trial = native.measure_attempt(folder, i, pair["names"], jobs, rows, info, False)
        if trial != recorded or trial != load(folder / f"attempt-{i}.json"):
            raise ValueError("timing attempt differs from trial receipts")
        seen.update(recorded["gaps"])
    expected = fronts.compare(pair, pair["attempts"][-1]["ab"])
    expected["gaps"].extend(sorted(seen))
    if any(pair[k] != v for k, v in expected.items()):
        raise ValueError("timing decision differs from trial receipts")


def verify(timing, scores, candidate, suite):
    if (timing / "invalid.json").exists():
        raise ValueError("failed preflight")
    request = load(timing / "request.json")
    plan = request["plan"]
    if (
        plan["mode"] != "frozen"
        or plan["candidate_sha"] != candidate
        or plan["base_sha"] != frozen.BASE
        or plan["suite_sha256"] != suite
    ):
        raise ValueError("unapproved source or workload")
    jobs = request["campaign"]["points"]
    if not all(re.fullmatch("[a-zA-Z0-9_-]+", k) for k in jobs):
        raise ValueError("invalid point name")
    audit.audit(timing)
    rows = load(timing / "verified.json")
    pairs = load(timing / "summary.json")["pairs"]
    supplements = {}
    for name, row in rows.items():
        supplements[name] = replay(scores / name, row, jobs[name], plan["tool_hashes"])
    for index, pair in enumerate(pairs):
        replay_timing(timing / str(index), pair, jobs, rows, request["hardware"])
        for side, name in zip("ab", pair["names"], strict=True):
            raw = pair[side]
            allowed = {"wall_s", "cpu_s", "peak_kib", "process_medians", "fps_total"}
            if raw["fps_total"] != raw["frames"] / raw["wall_s"]:
                raise ValueError("inconsistent throughput")
            if set(raw) - allowed != set(rows[name]):
                raise ValueError("extra fields in pair summary")
            pair[side] = raw | supplements[name]
    return (plan, rows), reduce_host(plan, jobs, pairs)


def combine(runs):
    checked = [item[0] for item in runs]
    differences = audit.compare_runs(checked, native_set=True)
    reports = [item[1] for item in runs]
    blocked = differences or any(row["vetoes"] for row in reports)
    return {
        "disposition": "blocked" if blocked else "requires independent review",
        "raw_or_ivf_variations": differences,
        "hosts": reports,
        "base_sha": frozen.BASE,
        "candidate_sha": checked[0][0]["candidate_sha"],
        "suite_sha256": checked[0][0]["suite_sha256"],
        "qualification": False,
    }


def review(args):
    if args.no_go:
        if args.run or args.candidate or args.suite:
            raise ValueError("no-go cannot consume any host results")
        return {
            "disposition": "no-go",
            "reason": args.no_go,
            "base_sha": frozen.BASE,
            "qualification": False,
        }
    if (
        not args.candidate
        or not re.fullmatch("[0-9a-f]{40}", args.candidate)
        or args.candidate == frozen.BASE
        or not args.suite
        or not re.fullmatch("[0-9a-f]{64}", args.suite)
        or not args.run
        or len(args.run) != 5
    ):
        raise ValueError("expected candidate revision, suite lock and five native runs")
    return combine([verify(path, scores, args.candidate, args.suite) for path, scores in args.run])


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--no-go", metavar="REASON")
    cli.add_argument("--run", type=Path, nargs=2, metavar=("TIMING", "SCORES"), action="append")
    cli.add_argument("--candidate")
    cli.add_argument("--suite")
    args = cli.parse_args()
    result = review(args)
    print(json.dumps(result, allow_nan=False, sort_keys=True, indent=2))
    if result["disposition"] != "requires independent review":
        sys.exit(1)
