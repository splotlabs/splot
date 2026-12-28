# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Run one predeclared, serial timing plan against independently scored streams."""

import argparse
import datetime
import fcntl
import json
import re
import sys
from fractions import Fraction
from hashlib import sha256
from pathlib import Path

import host
from fronts import compare, diagnostic, medians, positive, reduce_pairs, schedule

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "bench" if (ROOT / "bench/campaign.py").is_file() else ROOT))
import campaign
from measure import check_pairs, digest, ivf, rate_metrics, split_check, verify_input


def load(path):
    def invalid(value):
        raise ValueError(f"{path}: invalid number {value}")

    def unique(items):
        data = dict(items)
        if len(data) != len(items):
            raise ValueError(f"{path}: duplicate JSON field")
        return data

    return json.loads(path.read_text(), parse_constant=invalid, object_pairs_hook=unique)


def now():
    return datetime.datetime.now(datetime.UTC).isoformat()


def suite_digest(plan, jobs):
    """Same title bytes, revisions, settings and pair order across native hosts."""
    local = {"source", "binary", "threads", "cpus", "timeout", "audit"}
    points = {}
    for name, params in jobs.items():
        point = {k: v for k, v in params.items() if k not in local}
        point["revision"] = plan["builds"][params["binary"]]["revision"]
        points[name] = point
    data = json.dumps([points, plan["pairs"]], sort_keys=True, separators=(",", ":"))
    return sha256(data.encode()).hexdigest()


def verify_build(binary, info):
    sha = info["revision"]
    checkout = info["checkout"]
    if (
        not re.fullmatch("[0-9a-f]{40}", sha)
        or host.output("git", "-C", checkout, "rev-parse", "HEAD") != sha
        or host.output("git", "-C", checkout, "status", "--porcelain", "--untracked-files=no") != ""
    ):
        raise ValueError(f"source revision or tracked changes in {checkout}")
    if not all(info.get(k) for k in ("build_command", "toolchain", "target_flags")):
        raise ValueError("missing build provenance")
    verify_input(campaign.tool(binary), info["binary_sha256"])


KEYS = (
    "input_sha256",
    "title_id",
    "split",
    "width",
    "height",
    "depth",
    "frames",
    "fps",
    "chroma",
    "full_range",
    "keyint",
    "keys",
    "threads",
    "scorer_sha256",
    "avmdec_sha256",
    "frame_score_sha256",
)
OUTPUT = (
    "engine",
    "preset",
    "passes",
    "target_kbps",
    "payload_bits",
    "actual_kbps",
    "error_pct",
    "abs_error_pct",
    "xpsnr_y",
    "xpsnr_611",
    "worst_s_y",
    "peak_bits",
    "p95_bits",
    "decode_wall_s",
    "decode_cpu_s",
    "exe_sha256",
    "ivf_sha256",
    "raw_sha256",
    "packets",
)


def verify_score(folder, params, meta, binary_sha, tool_hashes):
    data = load(folder / "scored.json")
    for key, value in {**params, **meta, **tool_hashes, "exe_sha256": binary_sha}.items():
        if params["split"] == "dev" and key in ("class", "setting") and key not in data:
            continue
        if value != data.get(key):
            raise ValueError(f"{folder.name}: stale score for {key}")
    if data.get("saturated") or not all(
        positive(data.get(k))
        for k in ("xpsnr_y", "xpsnr_611", "worst_s_y", "decode_wall_s", "decode_cpu_s")
    ):
        raise ValueError(f"{folder.name}: invalid, absent or saturated quality or decoder cost")
    keys = data["keys"]
    if (
        data["immediate"] + data["implicit"] != data["frames"]
        or keys[:1] != [0]
        or keys != sorted(set(keys))
        or keys[-1] >= data["frames"]
        or not re.fullmatch("[a-f0-9]{64}", data["raw_sha256"])
    ):
        raise ValueError("invalid display count, keys or decode digest")
    stream = folder / "out.ivf"
    verify_input(stream, data["ivf_sha256"])
    fps = Fraction(data["fps"])
    splot = params["engine"] == "splot"
    bits, _ = ivf(
        stream,
        data["frames"],
        fps,
        (data["width"], data["height"]),
        sequential=splot,
        implicit=not splot,
    )
    rate = rate_metrics(bits, fps, data["target_kbps"], data["frames"])
    for k in (
        "payload_bits",
        "actual_kbps",
        "packets",
        "error_pct",
        "abs_error_pct",
        "peak_bits",
        "p95_bits",
    ):
        if rate[k] != data[k]:
            raise ValueError(f"{folder.name}: inconsistent {k}")
    logs = [
        (folder / f"encode{i + 1}.stderr").read_text(errors="replace")
        for i in range(len(data["processes"]))
    ]
    if data["analysis_bytes"]:
        verify_input(folder / "pass.log", data["stats_sha256"])
        if (folder / "pass.log").stat().st_size != data["analysis_bytes"]:
            raise ValueError("incorrect stats length")
    elif (folder / "pass.log").exists():
        raise ValueError("stale statistics")
    campaign.check_passes(
        params["engine"], params["passes"], logs, data["analysis_bytes"], audit=True
    )
    latency = folder / "latency.json"
    values, gaps = diagnostic(data, load(latency) if latency.is_file() else None)
    return dict(
        {k: data[k] for k in KEYS + OUTPUT},
        point=folder.name,
        diagnostic=values,
        diagnostic_gaps=gaps,
        scored_sha256=digest(folder / "scored.json"),
    )


def validate_manifest(plan, manifest, info):
    if plan["mode"] not in ("development", "frozen"):
        raise ValueError("no approved run")
    if plan["mode"] == "frozen" and plan["host"] not in ("intel", "apple"):
        raise ValueError("cannot consume holdouts on development hardware")
    count = host.placement(info, plan["host"], plan["budget"], plan["cpus"])
    jobs = manifest["points"]
    if not plan["pairs"] or not jobs:
        raise ValueError("no comparator")
    ids = {point for pair in plan["pairs"] for point in pair}
    if (
        set(jobs) != ids
        or len({tuple(pair) for pair in plan["pairs"]}) != len(plan["pairs"])
        or any(not re.fullmatch("[a-zA-Z0-9_-]+", name) for name in ids)
    ):
        raise ValueError("invalid names, duplicate pairs or incomplete comparison manifest")
    split_check(jobs.values())
    tools = {
        k + "_sha256": digest(campaign.tool(manifest["tools"][tool]))
        for k, tool in (("scorer", "splot"), ("avmdec", "avmdec"), ("frame_score", "frame_score"))
    }
    if tools != plan["tool_hashes"]:
        raise ValueError("scoring tools differ from plan")
    builds = plan["builds"]
    if plan["mode"] == "frozen" and plan["suite_sha256"] != suite_digest(plan, jobs):
        raise ValueError("native suite differs from the frozen workload")
    for binary, build in builds.items():
        verify_build(binary, build)
    splot = [builds[j["binary"]] for j in jobs.values() if j["engine"] == "splot"]
    if len({(b["toolchain"], b["build_command"], b["target_flags"]) for b in splot}) > 1:
        raise ValueError("Splot build settings differ")
    if plan["mode"] == "frozen" and (
        plan["base_sha"] == plan["candidate_sha"]
        or {b["revision"] for b in splot} != {plan["base_sha"], plan["candidate_sha"]}
    ):
        raise ValueError("frozen revisions are missing or inconsistent")
    settings = {}
    for name in sorted(jobs):
        params = jobs[name]
        if any(
            str(arg).startswith(("--stats", "--progress", "--trace", "--output", "-o"))
            for arg in params.get("extra", [])
        ):
            raise ValueError("timed extras cannot override outputs or enable diagnostics")
        if (
            params["threads"] != count
            or params.get("cpus", []) != plan["cpus"]
            or params["split"]
            not in (("holdout",) if plan["mode"] == "frozen" else ("dev", "calibration"))
            or not params.get("class")
            or not params.get("setting")
        ):
            raise ValueError(f"invalid placement, class, setting or split at {name}")
        setting = tuple(
            params.get(k)
            for k in (
                "engine",
                "binary",
                "passes",
                "preset",
                "lp",
                "tune",
                "content",
                "keyint",
                "fixed_keys",
                "extra",
            )
        )
        if settings.setdefault(params["setting"], setting) != setting:
            raise ValueError("one setting refers to multiple encoder configurations")
    return tools


def prepare(plan, manifest, scores, info):
    tools = validate_manifest(plan, manifest, info)
    jobs = manifest["points"]
    known, rows = {}, {}
    for name in sorted(jobs):
        params = jobs[name]
        path = Path(params["source"]).resolve()
        if path not in known:
            sha = verify_input(path, params["input_sha256"])
            known[path] = dict(campaign.y4m(path), input_sha256=sha)
        if known[path]["input_sha256"] != params["input_sha256"]:
            raise ValueError("source aliases disagree")
        build = plan["builds"][params["binary"]]
        row = verify_score(scores / name, params, known[path], build["binary_sha256"], tools)
        row.update(setting=params["setting"], source_sha=build["revision"])
        row["class"] = params["class"]
        if params["engine"] == "svt" and not plan["cpus"]:
            row["diagnostic_gaps"].append("SVT logical processor level does not pin workers")
        rows[name] = row
    for a, b in plan["pairs"]:
        if a == b or rows[a]["setting"] == rows[b]["setting"]:
            raise ValueError("no distinct comparator")
        check_pairs([rows[a]], [rows[b]], KEYS + ("class",))
    return rows


def trial(folder, job, score):
    folder.mkdir()
    source = Path(job["source"]).resolve()
    params = dict(job, audit=False)
    before = host.conditions()
    info = {"started": now(), "point": score["point"], "before": before}
    try:
        receipt = campaign.encode(folder, source, params, score)
        info.update(after=host.conditions(), ended=now())
        if not all(positive(receipt.get(k)) for k in ("wall_s", "cpu_s", "peak_kib")):
            raise ValueError("invalid trial cost")
        info.update(receipt)
        stream = folder / "out.ivf"
        info["ivf_sha256"] = digest(stream)
        if any(info[k] != score[k] for k in ("ivf_sha256", "exe_sha256")):
            raise ValueError("timed executable or encoded output differs from scored stream")
    except Exception as error:
        info["error"] = str(error)
        raise
    finally:
        campaign.write_json(folder / "trial.json", info)
    # The canonical scored stream is retained. Only discard an identical fresh output.
    stream.unlink()
    return info


def paired(folder, names, jobs, scores, machine):
    folder.mkdir()
    attempts, gaps = [], set()
    for attempt in range(3):
        receipt = {"attempt": attempt, "faults": []}
        attempts.append(receipt)
        for phase in ("aa", "ab"):
            rows = []
            for index, side in schedule():
                name = names[int(phase == "ab" and side == "b")]
                path = folder / f"{attempt}-{phase}-{index}-{side}"
                values = trial(path, jobs[name], scores[name])
                if not rows and phase == "aa":
                    initial = values["before"]
                for key in ("before", "after"):
                    gaps.update(host.missing(machine, values[key]))
                    receipt["faults"].extend(host.drift(initial, values[key]))
                if receipt["faults"]:
                    break
                rows.append(dict(values, pair=index, side=side))
            if receipt["faults"]:
                break
            receipt[phase] = medians(rows)
            if phase == "aa" and receipt["aa"]["aa_noise"] > 0.03 + 1e-12:
                receipt["faults"].append("A/A noise exceeds 3%")
                break
        campaign.write_json(folder / f"attempt-{attempt}.json", receipt)
        if not receipt["faults"]:
            costs = receipt["ab"]
            results = {}
            for side, name in zip("ab", names, strict=True):
                results[side] = dict(
                    scores[name],
                    **costs[side],
                    fps_total=scores[name]["frames"] / costs[side]["wall_s"],
                )
            result = compare(results, costs)
            result["gaps"].extend(sorted(gaps))
            return dict(result, attempts=attempts)
    return {"blocked": "no clean batch", "attempts": attempts, "gaps": sorted(gaps)}


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("plan", type=Path)
    cli.add_argument("manifest", type=Path)
    cli.add_argument("scores", type=Path)
    cli.add_argument("out", type=Path)
    cli.add_argument("--plan-sha256", required=True)
    cli.add_argument("--check-only", action="store_true")
    args = cli.parse_args()
    verify_input(args.plan, args.plan_sha256)
    plan = load(args.plan)
    if plan["mode"] == "no-go":
        raise SystemExit("No-go recorded. No inputs opened.")
    verify_input(args.manifest, plan["manifest_sha256"])
    manifest = load(args.manifest)
    info = host.inventory()
    args.out.mkdir(parents=True)
    campaign.write_json(
        args.out / "request.json",
        {
            "plan": plan,
            "campaign": manifest,
            "plan_sha256": args.plan_sha256,
            "hardware": info,
            "started": now(),
            "schema": 1,
        },
    )
    try:
        scores = prepare(plan, manifest, args.scores, info)
        campaign.write_json(args.out / "verified.json", scores)
    except Exception as error:
        campaign.write_json(args.out / "invalid.json", {"reason": str(error)})
        raise
    if args.check_only:
        print("Checked inputs and receipts. No timing jobs ran.")
        return
    results = []
    for index, names in enumerate(plan["pairs"]):
        folder = args.out / str(index)
        try:
            result = paired(folder, names, manifest["points"], scores, info)
        except (ValueError, KeyError, OSError, TimeoutError) as error:
            result = {"blocked": str(error)}
        result["names"] = names
        campaign.write_json(folder / "pair.json", result)
        print(index, names, result.get("blocked", "timed"), flush=True)
        results.append(result)
    for source, sha in {(j["source"], j["input_sha256"]) for j in manifest["points"].values()}:
        verify_input(source, sha)
    reduced = reduce_pairs(results)
    campaign.write_json(args.out / "summary.json", dict(**reduced, pairs=results, ended=now()))
    if any("blocked" in entry for entry in results):
        raise SystemExit("Incomplete timing campaign. See blocked pairs.")


if __name__ == "__main__":
    with Path(__file__).open() as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        main()
