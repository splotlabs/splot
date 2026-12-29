# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Export cloud timing attempts for review. Blocked campaigns stay blocked."""

import argparse
import sys
from pathlib import Path

from tables import save

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str((ROOT if (ROOT / "timing").is_dir() else ROOT.parent) / "timing"))
import audit
import latency
from native import digest, load, measure_attempt, schedule, suite_digest


def status(attempts, result):
    if not 1 <= len(attempts) <= 3 or any(not row["faults"] for row in attempts[:-1]):
        raise ValueError("invalid number or order of attempts")
    if attempts[-1]["faults"]:
        if (
            len(attempts) != 3
            or result.get("blocked") != "no clean batch"
            or "matched_time" in result
        ):
            raise ValueError("blocked campaign promoted or truncated")
        return "blocked"
    if "blocked" in result or type(result.get("matched_time")) is not bool:
        raise ValueError("missing pair status")
    return "costs within 5%" if result["matched_time"] else "unmatched"


def pairs(folder, request, scores):
    plan = request["plan"]
    jobs = request["campaign"]["points"]
    if suite_digest(plan, jobs) != plan["suite_sha256"] or set(jobs) != set(scores):
        raise ValueError("points disagree")
    results = load(folder / "summary.json")["pairs"]
    rows = []
    for i, (names, result) in enumerate(zip(plan["pairs"], results, strict=True)):
        path = folder / str(i)
        if names != result["names"] or load(path / "pair.json") != result:
            raise ValueError("pair mismatch")
        attempts = result["attempts"]
        verdict = status(attempts, result)
        if verdict != "blocked":
            audit.check_pair(path, names, scores, result, jobs)
        for j, attempt in enumerate(attempts):
            actual = measure_attempt(path, j, names, jobs, scores, request["hardware"], False)
            if actual != attempt or load(path / f"attempt-{j}.json") != attempt:
                raise ValueError("attempt changed")
            for phase in ("aa", "ab"):
                if phase not in attempt:
                    continue
                section = attempt[phase]
                for order, side in schedule():
                    file = path / f"{j}-{phase}-{order}-{side}" / "trial.json"
                    point = load(file)
                    row = {
                        "a": names[0],
                        "b": names[1],
                        "attempt": j,
                        "phase": phase,
                        "order": order,
                        "side": side,
                        "point": point["point"],
                        "faults": attempt["faults"],
                        "pair_cost_status": verdict,
                        "aa_noise": attempt["aa"]["aa_noise"],
                        "trial_sha256": digest(file),
                    }
                    for key in ("wall_s", "cpu_s", "peak_kib"):
                        row[key] = point[key]
                        row["median_" + key] = section[side][key]
                        row["paired_ratio_" + key] = section["median_ratio"][key]
                    rows.append(row)
    if not rows:
        raise ValueError("no complete phases")
    return rows


def export(root, prefix):
    folder = root / "results"
    request = load(folder / "request.json")
    plan = request["plan"]
    if (
        plan["mode"] != "development"
        or plan["host"] != "development"
        or request["plan_sha256"] != digest(root / "plan.json")
        or load(root / "plan.json") != plan
        or plan["manifest_sha256"] != digest(root / "campaign.json")
        or load(root / "campaign.json") != request["campaign"]
    ):
        raise ValueError("development plans with matching campaign only")
    scores = load(folder / "verified.json")
    rows = pairs(folder, request, scores)
    points, diagnostics = [], []
    for name, score in scores.items():
        keys = (
            "input_sha256",
            "exe_sha256",
            "source_sha",
            "scored_sha256",
            "ivf_sha256",
            "raw_sha256",
            "frames",
            "packets",
            "fps",
            "threads",
            "passes",
            "target_kbps",
            "payload_bits",
            "actual_kbps",
            "xpsnr_y",
            "xpsnr_611",
            "worst_s_y",
            "peak_bits",
        )
        ident = {key: score[key] for key in keys}
        path = root / "scores" / name
        job = request["campaign"]["points"][name]
        if (
            ident["exe_sha256"] != plan["builds"][job["binary"]]["binary_sha256"]
            or ident["source_sha"] != plan["builds"][job["binary"]]["revision"]
            or ident["scored_sha256"] != digest(path / "scored.json")
            or ident["ivf_sha256"] != digest(path / "out.ivf")
        ):
            raise ValueError("score or executable lock changed")
        points.append({"point": name, "plan_sha256": request["plan_sha256"], **ident})
        data = score.get("diagnostic")
        if data:
            if latency.replay(path, job, score) != data or data != load(path / "latency.json"):
                raise ValueError("inconsistent latency")
            diagnostics.append(
                {
                    "point": name,
                    "latency_sha256": digest(path / "latency.json"),
                    **{k: v for k, v in data.items() if not isinstance(v, dict) and k != "trials"},
                }
            )
    for label, out in (("costs", rows), ("diagnostic", diagnostics), ("points", points)):
        if out:
            save(Path(f"{prefix}.{label}.csv"), out, list(out[0]))
            print(label, len(out))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("run", type=Path)
    cli.add_argument("prefix", type=Path)
    args = cli.parse_args()
    export(args.run, args.prefix)
