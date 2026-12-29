# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Export audited cloud trials, retaining blocked attempts and separate pass diagnostics."""

import argparse
import collections
import json
from pathlib import Path

import cloud_costs
import lab_run as lab
from tables import save

COSTS = ("wall_s", "cpu_s", "peak_kib")
SCORES = (
    "title_id",
    "preset",
    "passes",
    "target_kbps",
    "keyint",
    "threads",
    "frames",
    "fps",
    "depth",
    "input_sha256",
    "exe_sha256",
    "source_sha",
    "ivf_sha256",
    "raw_sha256",
    "frame_score_sha256",
    "scorer_sha256",
    "avmdec_sha256",
    "scored_sha256",
    "packets",
    "payload_bits",
    "actual_kbps",
    "error_pct",
    "xpsnr_y",
    "xpsnr_611",
    "psnr_y",
    "worst_s_y",
    "last_s_y",
    "p95_jump_y",
    "peak_bits",
    "p95_bits",
    "decode_wall_s",
    "decode_cpu_s",
)
DIAGNOSTICS = (
    "first_packet_s",
    "p99_packet_interval_s",
    "drain_s",
    "pass1_wall_s",
    "pass1_cpu_s",
    "pass2_wall_s",
    "pass2_cpu_s",
    "cpu_resolution_s",
    "analysis_s",
    "rewind_and_setup_s",
    "launch_to_driver_s",
    "flush_to_eos_s",
    "process_wall_s",
    "process_cpu_s",
)


def summary(tag, path, result):
    aa = result["attempts"]
    verdict = cloud_costs.status(aa, result)
    left, right = result["names"]
    row = {
        "study": tag,
        "control": left,
        "trial": right,
        "status": verdict,
        "pair_sha256": lab.digest(path / "pair.json"),
        "batches": len(aa),
        "aa_noise": [p.get("aa", {}).get("aa_noise", "incomplete") for p in aa],
        "faults": [msg for part in aa for msg in part["faults"]],
        "gaps": sorted({msg for part in aa for msg in part["gaps"]} | set(result.get("gaps", []))),
        "guards": result.get("guards", []),
    }
    for k in COSTS:
        for side in "ab":
            row[f"{side}_{k}"] = result.get(side, {}).get(k)
        row[f"ratio_{k}"] = result.get("ratios", {}).get(k)
        row[f"paired_{k}"] = None if verdict == "blocked" else aa[-1]["ab"]["median_ratio"][k]
    return row


def receipts(tag, path, result):
    records = []
    for i, batch in enumerate(result["attempts"]):
        for phase in ("aa", "ab"):
            for order, side in lab.fronts.schedule():
                folder = path / f"{i}-{phase}-{order}-{side}"
                receipt = folder / "trial.json"
                if not receipt.exists():
                    if not batch["faults"] or phase in batch:
                        raise ValueError("missing trial")
                    continue
                point = lab.load(receipt)
                row = {
                    "study": tag,
                    "control": result["names"][0],
                    "trial": result["names"][1],
                    "batch": i,
                    "phase": phase,
                    "order": order,
                    "side": side,
                    "point": point["point"],
                    "ivf_sha256": point["ivf_sha256"],
                    "trial_sha256": lab.digest(receipt),
                    "policy_sha256": lab.digest(folder / "policy.json"),
                    "faults": batch["faults"],
                }
                records.append(row | {k: point[k] for k in COSTS})
    return records


def collect(folder, binding, stage):
    run = lab.load(folder / "settings.json")
    jobs = run["jobs"]
    sample = next(iter(jobs.values()))
    tag = folder.name
    fingerprint = lab.digest(folder / "settings.json")
    full = lab.configuration(
        Path(sample["source"]).parent,
        sample["title_id"],
        sample["preset"],
        sample["target_kbps"],
        sample["keyint"],
        [":".join(p) for p in run["pairs"]],
        sample["cpus"][0],
    )
    if run != full:
        raise ValueError("changed study")
    tables = collections.defaultdict(list)
    scores = {}
    for name, job in jobs.items():
        dest = folder / name
        score = lab.verify_point(dest, job, run["tools"])
        meta = {
            "study": tag,
            "arm": name,
            "settings_sha256": fingerprint,
            "policy": json.dumps(score["experiment"], sort_keys=True, separators=(",", ":")),
        }
        tables["points"].append(meta | {k: score[k] for k in SCORES})
        if stage == "score":
            continue
        report = lab.sample_latency(dest, job, score, binding, run["host"], False)
        if lab.load(dest / "experimental-latency.json") != report:
            raise ValueError("changed split measurements")
        score["diagnostic"], score["diagnostic_gaps"] = lab.fronts.diagnostic(score, report)
        scores[name] = score
        for trial in (*lab.latency.TRIALS, "median"):
            if trial == "median":
                sample = report
                fingerprint_trial = lab.digest(dest / "experimental-latency.json")
            else:
                file = dest / "latency.raw" / trial
                record = lab.load(file / "trial.json")
                fingerprint_trial = report["trial_sha256"][trial]
                sample = lab.latency.sample(file, score, record, record["process"]["argv"])
            tables["split"].append(
                {
                    "study": tag,
                    "arm": name,
                    "trial": trial,
                    "trial_sha256": fingerprint_trial,
                    "runtime_simd": sample["runtime_simd"],
                    "gaps": sample["measurement_gaps"],
                    **{k: sample.get(k) for k in DIAGNOSTICS},
                }
            )
    if stage == "audit":
        for i, names in enumerate(run["pairs"]):
            path = folder / str(i)
            left, right = [scores[k] for k in names]
            if any(left[k] != right[k] for k in lab.native.KEYS):
                raise ValueError("mismatched source, structure or settings")
            result = lab.paired(path, names, jobs, scores, run["host"], False)
            if result != lab.load(path / "pair.json"):
                raise ValueError("changed pair")
            tables["pairs"].append(summary(tag, path, result))
            tables["trials"].extend(receipts(tag, path, result))
    return tables


def export(folders, prefix, binding, stage):
    if len({f.name for f in folders}) != len(folders) or not folders:
        raise ValueError("need distinct studies")
    tables = collections.defaultdict(list)
    for folder in folders:
        for name, rows in collect(folder, binding, stage).items():
            tables[name].extend(rows)
    for label, rows in tables.items():
        path = prefix.with_suffix("." + label + ".csv")
        if not rows or path.exists():
            raise ValueError("empty or preexisting result")
    for label, rows in tables.items():
        save(prefix.with_suffix("." + label + ".csv"), rows, list(rows[0]))
        print(label, len(rows))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("prefix", type=Path)
    cli.add_argument("folders", type=Path, nargs="+")
    cli.add_argument("--binding", type=Path)
    cli.add_argument("--stage", choices=("score", "split", "audit"), default="audit")
    args = cli.parse_args()
    if args.stage != "score" and args.binding is None:
        cli.error("pass --binding for diagnostics")
    export(args.folders, args.prefix, args.binding, args.stage)
