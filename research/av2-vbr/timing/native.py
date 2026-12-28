# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Run one predeclared, serial timing plan against independently scored streams."""

import argparse
import csv
import datetime
import itertools
import json
import math
import re
import sys
from contextlib import nullcontext
from fractions import Fraction
from hashlib import sha256
from pathlib import Path

import frozen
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
    contract = [points, plan["pairs"]]
    if plan["mode"] == "frozen":
        contract.extend(
            [
                plan["sealed_sha256"],
                plan["base_sha"],
                plan["candidate_sha"],
                frozen.ORACLE,
                frozen.sources(),
            ]
        )
    data = json.dumps(contract, sort_keys=True, separators=(",", ":"))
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
    "psnr_y",
    "worst_s_y",
    "worst_at",
    "last_s_y",
    "p95_jump_y",
    "std_y",
    "peak_bits",
    "p95_bits",
    "decode_wall_s",
    "decode_cpu_s",
    "exe_sha256",
    "ivf_sha256",
    "raw_sha256",
    "packets",
)


def verify_processes(folder, params, data):
    source = Path(params["source"]).resolve()
    commands = campaign.commands(campaign.tool(params["binary"]), params, source, data)
    if len(commands) != len(data["processes"]):
        raise ValueError("unexpected process count")
    for i, (cmd, process) in enumerate(zip(commands, data["processes"], strict=True), 1):
        cpus = params.get("cpus", [])
        argv = process.get("argv", [])
        if cpus:
            if not argv or Path(argv[0]).name != "taskset":
                raise ValueError("missing process affinity")
            cmd = [argv[0], "-c", ",".join(map(str, cpus))] + cmd
        if (
            process.get("exit") != 0
            or argv != cmd
            or process != load(folder / f"encode{i}.json")
            or not all(positive(process.get(k)) for k in ("wall_s", "cpu_s", "peak_kib"))
        ):
            raise ValueError("invalid process receipt or command")


def verify_quality(folder, data, bits, pts):
    if load(folder / "packets.json") != {"bits": bits, "pts": pts}:
        raise ValueError("packet receipts differ from IVF")
    for step in ("validate", "inspect", "decode", "scores", "reference"):
        process = load(folder / f"{step}.json")
        if process["exit"] != 0:
            raise ValueError(f"{step} failed")
        if step == "reference" and any(
            process[k] != data["decode_" + k] for k in ("wall_s", "cpu_s")
        ):
            raise ValueError("decoder cost mismatch")
    with (folder / "reference.csv").open(newline="") as stream:
        if [8 * int(p["bytes"]) for p in csv.DictReader(stream)] != bits:
            raise ValueError("AVM packet sizes differ from IVF")
    with (folder / "scores.stdout").open(newline="") as stream:
        scores = list(csv.DictReader(stream))
    count = data["frames"]
    if len(scores) != count + 1 or any(
        int(row["index"]) != i or row["kind"] != ("video" if i == count else "frame")
        for i, row in enumerate(scores)
    ):
        raise ValueError("missing, reordered or duplicate frame scores")
    quality = [float(row["xpsnr_y"]) for row in scores[:-1]]
    if not all(map(math.isfinite, quality)):
        raise ValueError("saturated frame score")
    # Prefix sums and order statistics replay the rolling scorer independently.
    prefix = list(itertools.accumulate(quality, initial=0.0))
    span = min(count, math.ceil(Fraction(data["fps"])))
    windows = [(prefix[i] - prefix[i - span]) / span for i in range(span, count + 1)]
    changes = sorted(abs(b - a) for a, b in itertools.pairwise(quality))
    mean = math.fsum(quality) / count
    y, u, v = (float(scores[-1]["xpsnr_" + k]) for k in "yuv")
    expected = {
        "psnr_y": float(scores[-1]["psnr_y"]),
        "xpsnr_y": y,
        "xpsnr_611": 0.75 * y + 0.125 * (u + v),
        "worst_s_y": min(windows),
        "last_s_y": windows[-1],
        "p95_jump_y": changes[(95 * len(changes) - 1) // 100] if changes else 0,
        "std_y": math.sqrt(math.fsum((x - mean) ** 2 for x in quality) / count),
    }
    at = data["worst_at"]
    if not 0 <= at < len(windows) or abs(windows[at] - min(windows)) > 1e-8:
        raise ValueError("worst window location disagrees with frame scores")
    for field, value in expected.items():
        if not math.isfinite(value) or not math.isclose(data[field], value, abs_tol=1e-8):
            raise ValueError(f"archived {field} disagrees with reference scores")


def check_job(params):
    flags = params.get("extra", [])
    if params.get("trace") or params.get("experiment"):
        raise ValueError("use untraced campaign points with no experimental environment")
    if flags and params["engine"] != "splot":
        raise ValueError("competitor overrides must be explicit campaign settings")
    reserved = {
        "--stats",
        "--progress",
        "--trace",
        "--output",
        "--two-pass",
        "--threads",
        "--preset",
        "--bitrate",
        "--keyint",
        "--content",
        "--rc",
        "--limit",
    }
    if any(str(arg).startswith("-o") or str(arg).partition("=")[0] in reserved for arg in flags):
        raise ValueError("extra arguments override the measured command or enable diagnostics")


def verify_score(folder, params, meta, binary_sha, tool_hashes, *, require_logs=True):
    data = load(folder / "scored.json")
    check_job(data)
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
    bits, pts = ivf(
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
    verify_quality(folder, data, bits, pts)
    verify_processes(folder, params, data)
    logs = campaign.read_pass_logs(folder, params["engine"], len(data["processes"]))
    if data["analysis_bytes"]:
        verify_input(folder / "pass.log", data["stats_sha256"])
        if (folder / "pass.log").stat().st_size != data["analysis_bytes"]:
            raise ValueError("incorrect stats length")
    elif (folder / "pass.log").exists():
        raise ValueError("stale statistics")
    campaign.check_passes(
        params["engine"], params["passes"], logs, data["analysis_bytes"], audit=require_logs
    )
    if params["engine"] == "nyav2":
        if data["analysis_bytes"]:
            campaign.verify_nyav2(folder / "pass.log", data["frames"], logs[0])
        evidence = rf"^{data['frames']} pictures, .* {params['threads']} threads,"
        if any(not re.search(evidence, log, re.MULTILINE) for log in logs):
            raise ValueError("unverified NYAV2 picture count or worker budget")
    latency = folder / "latency.json"
    sample = load(latency) if latency.is_file() else None
    if sample and sample.get("schema") == 1 and splot:
        from latency import replay

        if sample != replay(folder, params, data):
            raise ValueError("latency receipt disagrees with raw traces")
    values, gaps = diagnostic(data, sample)
    if sample and (sample.get("schema") != 1 or not splot):
        gaps.append("latency receipt lacks independently replayed probe evidence")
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
    host.check_environment()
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
    if plan["mode"] == "frozen":
        oracle = builds.get(manifest["tools"]["avmdec"])
        if not oracle or oracle["revision"] != frozen.ORACLE:
            raise ValueError("the pinned AVM decoder source and build are required")
        for binary in set(builds) | {
            manifest["tools"][k] for k in ("splot", "avmdec", "frame_score")
        }:
            host.require_native(campaign.tool(binary), info["os"])
        frozen.check_grid(plan, jobs, frozen.title_register(plan, check_staging=True))
    settings = {}
    for name in sorted(jobs):
        params = jobs[name]
        check_job(params)
        if (
            params["threads"] != count
            or params.get("cpus", []) != plan["cpus"]
            or params["split"]
            not in (("sealed",) if plan["mode"] == "frozen" else ("dev", "calibration"))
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
                "analysis_preset",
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
    for a, b in plan["pairs"]:
        left, right = jobs[a], jobs[b]
        if a == b or left["setting"] == right["setting"]:
            raise ValueError("no distinct comparator")
        for field in ("input_sha256", "title_id", "class", "target_kbps", "keyint"):
            if left[field] != right[field]:
                raise ValueError(f"{field} mismatch before encoding")
        if ("--low-delay" in left.get("extra", [])) != ("--low-delay" in right.get("extra", [])):
            raise ValueError("prediction structures differ")
    return tools


def verified_jobs(plan, manifest):
    jobs = manifest["points"]
    known = {}
    for name in sorted(jobs):
        params = jobs[name]
        path = Path(params["source"]).resolve()
        if path not in known:
            sha = verify_input(path, params["input_sha256"])
            known[path] = dict(campaign.y4m(path), input_sha256=sha)
        if known[path]["input_sha256"] != params["input_sha256"]:
            raise ValueError("source aliases disagree")
        yield name, params, known[path], plan["builds"][params["binary"]]


def prepare(plan, manifest, scores, info):
    tools = validate_manifest(plan, manifest, info)
    rows = {}
    for name, params, meta, build in verified_jobs(plan, manifest):
        path = Path(params["source"]).resolve()
        row = verify_score(scores / name, params, meta, build["binary_sha256"], tools)
        row.update(
            setting=params["setting"],
            source_sha=build["revision"],
            executable=campaign.tool(params["binary"]),
            source=str(path),
        )
        row["class"] = params["class"]
        row["suite"] = params.get("suite", params["split"])
        if params["engine"] == "svt" and not plan["cpus"]:
            row["diagnostic_gaps"].append("SVT logical processor level does not pin workers")
        rows[name] = row
    for a, b in plan["pairs"]:
        check_pairs([rows[a]], [rows[b]], KEYS + ("class", "suite"))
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
        verify_processes(folder, params, dict(score, processes=receipt["processes"]))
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


def measure_attempt(folder, attempt, names, jobs, scores, machine, fresh):
    gaps = set()
    receipt = {"attempt": attempt, "faults": []}
    for phase in ("aa", "ab"):
        rows = []
        for index, side in schedule():
            name = names[int(phase == "ab" and side == "b")]
            path = folder / f"{attempt}-{phase}-{index}-{side}"
            if fresh:
                values = trial(path, jobs[name], scores[name])
            else:
                record = path / "trial.json"
                if not record.is_file():
                    return None
                values = load(record)
                if "error" in values:
                    raise ValueError("trial failed during interrupted measurement")
                if "ivf_sha256" not in values:
                    return None
                if values["point"] != name or any(
                    values[k] != scores[name][k] for k in ("exe_sha256", "ivf_sha256")
                ):
                    raise ValueError("archived attempt changed encoder or stream")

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
    return dict(receipt, gaps=sorted(gaps))


def paired(folder, names, jobs, scores, machine, journal=None):
    folder.mkdir(exist_ok=bool(journal))
    attempts, gaps = [], set()
    for attempt in range(3):
        path = folder / f"attempt-{attempt}.json"
        roots = [
            folder / f"{attempt}-{phase}-{index}-{side}"
            for phase in ("aa", "ab")
            for index, side in schedule()
        ]
        key = f"{folder.name}-{attempt}"
        if journal and journal.pending(key, path):
            # A stop after all trials must retain the batch, including a failed A/A.
            complete = measure_attempt(folder, attempt, names, jobs, scores, machine, False)
            if complete is not None:
                campaign.write_json(path, complete)
        batch = journal.unit(key, [*roots, path], path) if journal else nullcontext(True)
        with batch as fresh:
            receipt = measure_attempt(folder, attempt, names, jobs, scores, machine, fresh)
            if fresh:
                campaign.write_json(path, receipt)
            elif receipt != load(path):
                raise ValueError("archived attempt differs from trial receipts")
        attempts.append(receipt)
        gaps.update(receipt["gaps"])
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
    import audit
    import checkpoint

    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("plan", type=Path)
    cli.add_argument("manifest", type=Path)
    cli.add_argument("scores", type=Path)
    cli.add_argument("out", type=Path)
    cli.add_argument("--plan-sha256", required=True)
    cli.add_argument("--check-only", action="store_true")
    checkpoint.options(cli)
    args = cli.parse_args()
    if args.check_only and (args.resume or args.restart_interrupted):
        raise ValueError("preflight uses a fresh directory")
    verify_input(args.plan, args.plan_sha256)
    plan = load(args.plan)
    if plan["mode"] == "no-go":
        raise SystemExit("No-go recorded. No inputs opened.")
    verify_input(args.manifest, plan["manifest_sha256"])
    manifest = load(args.manifest)
    info = host.inventory()
    if args.resume:
        if not (args.out / "verified.json").is_file() or (args.out / "invalid.json").exists():
            raise ValueError("no successful preflight to resume")
        if any(
            (args.out / str(i) / "pair.json").is_file()
            and "blocked" in load(args.out / str(i) / "pair.json")
            for i in range(len(plan["pairs"]))
        ):
            raise ValueError("blocked pair cannot be resumed")
        started = load(args.out / "request.json")["started"]
    else:
        started = now()
        args.out.mkdir(parents=True)
    checkpoint.retain(
        args.out / "request.json",
        {
            "plan": plan,
            "campaign": manifest,
            "plan_sha256": args.plan_sha256,
            "hardware": info,
            "harness_sha256": frozen.sources(),
            "started": started,
            "schema": 1,
        },
    )
    try:
        scores = prepare(plan, manifest, args.scores, info)
        traces = (args.scores / ".diagnostic-checkpoints").exists()
        for name, row in scores.items():
            folder = args.scores / name
            if (
                row["engine"] == "splot"
                and (traces or (folder / "latency.raw").exists())
                and not (folder / "latency.json").is_file()
            ):
                raise ValueError(f"{name}: unfinished diagnostic stage")
        checkpoint.retain(args.out / "verified.json", scores)
    except Exception as error:
        if not args.resume:
            campaign.write_json(args.out / "invalid.json", {"reason": str(error)})
        raise
    if args.check_only:
        print("Checked inputs and receipts. No timing jobs ran.")
        return
    journal = checkpoint.Journal(
        args, args.out, "timing", info, verified=digest(args.out / "verified.json")
    )
    results = []
    for index, names in enumerate(plan["pairs"]):
        folder = args.out / str(index)
        try:
            result = paired(folder, names, manifest["points"], scores, info, journal)
            if "blocked" not in result:
                audit.check_pair(folder, names, scores, result, manifest["points"])
        except (ValueError, KeyError, OSError, TimeoutError) as error:
            if args.resume:
                raise
            result = {"blocked": str(error)}
        result["names"] = names
        checkpoint.retain(folder / "pair.json", result)
        print(index, names, result.get("blocked", "timed"), flush=True)
        results.append(result)
    for source, sha in {(j["source"], j["input_sha256"]) for j in manifest["points"].values()}:
        verify_input(source, sha)
    reduced = reduce_pairs(results)
    summary = args.out / "summary.json"
    ended = load(summary)["ended"] if args.resume and summary.exists() else now()
    checkpoint.retain(summary, dict(**reduced, pairs=results, ended=ended))
    if any("blocked" in entry for entry in results):
        raise SystemExit("Incomplete timing campaign. See blocked pairs.")


if __name__ == "__main__":
    import checkpoint

    with checkpoint.lock():
        main()
