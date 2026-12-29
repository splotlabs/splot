# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Replay and share single-trial preset screens without promoting any cost match."""

import argparse
import csv
import json
import math
import sys
from pathlib import Path

from tables import save

ROOT = Path(__file__).resolve().parent
LAB = ROOT if (ROOT / "bracket").is_dir() else ROOT.parent
sys.path[:0] = [str(LAB / "bracket"), str(LAB / "timing")]
import match
from native import campaign, digest, load, suite_digest, verify_input, verify_score

import bracket

FIELDS = [
    "point",
    "title_id",
    "engine",
    "preset",
    "passes",
    "target_kbps",
    "threads",
    "width",
    "height",
    "depth",
    "frames",
    "fps",
    "keyint",
    "keys",
    "packets",
    "implicit",
    "show_existing",
    "analysis_bytes",
    "payload_bits",
    "actual_kbps",
    "error_pct",
    "xpsnr_y",
    "xpsnr_611",
    "psnr_y",
    "worst_s_y",
    "worst_at",
    "last_s_y",
    "p95_jump_y",
    "peak_bits",
    "p95_bits",
    "qmin",
    "qmax",
    "quantized",
    "q1_count",
    "timing",
    "cpu_s",
    "wall_s",
    "peak_kib",
    "decode_cpu_s",
    "decode_wall_s",
    "source_sha",
    "input_sha256",
    "exe_sha256",
    "scorer_sha256",
    "avmdec_sha256",
    "frame_score_sha256",
    "scored_sha256",
    "ivf_sha256",
    "raw_sha256",
    "diagnostic_gaps",
]


def brief(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)


def report(folder, plan, jobs):
    snapshot = load(folder / "checkpoint.json")
    expected = match.report(plan, jobs, snapshot["rows"], snapshot["failures"])
    published = load(folder / "screen.json")
    if brief(published) != brief(expected) or published["matched_time"]:
        raise ValueError("screen changed or improperly qualified")
    return published


def check_cost(root, job, meta, build, context, name):
    score_dir = root / "scores" / name
    data = verify_score(score_dir, job, meta, build["binary_sha256"], context["tool_hashes"])
    data.update(setting=job["setting"], source_sha=build["revision"])
    bracket.costs(score_dir, job, data, False, context["machine"])
    bracket.costs(root / "trials" / name, job, data, True, context["machine"])
    return data


def blocked(path, job, error):
    """Report where the quality filter tripped without reintroducing a rate point."""
    score = path / "scored.json"
    if not score.is_file():
        return {"error": error}
    row = load(score)
    if row["input_sha256"] != job["input_sha256"]:
        raise ValueError("wrong excluded source")
    with (path / "scores.stdout").open() as stream:
        samples = [s for s in csv.DictReader(stream) if s["kind"] == "frame"]
    if len(samples) != job["frames"]:
        raise ValueError("incomplete excluded samples")
    return {
        "error": error,
        "reason": row.get("temporal_exclusion"),
        "scored_sha256": digest(score),
        "ivf_sha256": row["ivf_sha256"],
        "nonfinite_y": sum(not math.isfinite(float(s["xpsnr_y"])) for s in samples),
    }


def collect(root, folders, prefix):
    context = load(root / "context.json")
    rows, plans, ratios, curves = {}, [], [], []
    for name in folders:
        folder = root / name
        plan = load(folder / "plan.json")
        manifest = folder / "campaign.json"
        if (
            digest(manifest) != plan["manifest_sha256"]
            or plan["builds"] != context["builds"]
            or plan["cpus"] != context["cpus"]
        ):
            raise ValueError("different builds, CPU placement or campaign")
        jobs = load(manifest)["points"]
        if suite_digest(plan, jobs) != plan["suite_sha256"] or any(
            j["split"] != "dev" for j in jobs.values()
        ):
            raise ValueError("development plans only")
        data = report(folder, plan, jobs)
        first = next(iter(jobs.values()))
        source = Path(first["source"])
        verify_input(source, first["input_sha256"])
        meta = campaign.y4m(source)
        plans.append(
            {
                "name": name,
                "anchor": data["anchor"],
                "successes": len(data["rows"]),
                "failures": len(data["failures"]),
                "context_sha256": digest(root / "context.json"),
                "plan_sha256": digest(folder / "plan.json"),
                "campaign_sha256": plan["manifest_sha256"],
                "screen_sha256": digest(folder / "screen.json"),
                "gaps": data["gaps"],
            }
        )
        commands = load(folder / "commands.json")
        for point, job in jobs.items():
            build = plan["builds"][job["binary"]]
            result = {
                "point": point,
                "source_sha": build["revision"],
                "exe_sha256": build["binary_sha256"],
                "commands": brief(commands[point]).replace(str(source), source.name),
                **{
                    k: job[k]
                    for k in (
                        "engine",
                        "preset",
                        "title_id",
                        "input_sha256",
                        "passes",
                        "target_kbps",
                    )
                },
            }
            try:
                replay = check_cost(root, job, meta, build, context, point)
            except (ValueError, KeyError, TypeError, OSError, TimeoutError) as err:
                if str(err) != data["failures"].get(point):
                    raise
                result.update(blocked(root / "scores" / point, job, str(err)))
            else:
                if (
                    brief(replay) != brief(data["rows"][point])
                    or replay["timing"] != "direct-single"
                ):
                    raise ValueError("stale or indirect cost")
                result.update({k: replay.get(k) for k in FIELDS})
                result["trial_sha256"] = digest(root / "trials" / point / "trial.json")
                result["effective"] = brief(replay["effective"])
                result["passes_cost"] = brief(replay.get("passes_cost"))
            if rows.setdefault(point, result) != result:
                raise ValueError("conflicting duplicate point")
        for pair in data["comparisons"]:
            left, right = pair["names"]
            ratios.append(
                {
                    "name": name,
                    "rival": left,
                    "splot": right,
                    "blocked": pair.get("blocked"),
                    "inside_single_sample_5pct": pair.get("inside_single_sample_5pct"),
                    "matched_time": False,
                    **pair.get("ratios", {}),
                }
            )
        for key, row in data["curves"].items():
            curves.append(
                {"name": name, "pair": key, "diagnostic_only": True, "result": brief(row)}
            )
    for label, table in (
        ("plans", plans),
        ("points", list(rows.values())),
        ("pairs", ratios),
        ("curves", curves),
    ):
        fields = list(dict.fromkeys(k for row in table for k in row))
        save(Path(f"{prefix}.{label}.csv"), table, fields)
        print(label, len(table))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("prefix", type=Path)
    cli.add_argument("folders", nargs="+")
    args = cli.parse_args()
    collect(args.root, args.folders, args.prefix)
