# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Collect separate Splot latency receipts or audit them against untraced scores."""

import argparse
import os
import time
from pathlib import Path

import checkpoint
import events
import host
import native
from native import campaign, digest, load, verify_input

TRIALS = ("warmup", "trial-1", "trial-2", "trial-3")


def binding(folder):
    receipt = load(folder / "binding.json")
    verify_input(folder / "source.json", receipt["source_sha256"])
    source = load(folder / "source.json")
    verify_input(folder / "driver.patch", source["patch_sha256"])
    verify_input(campaign.tool(receipt["probe"]), receipt["instrumented_exe_sha256"])
    if (
        receipt["revision"] != source["revision"]
        or receipt["exe_sha256"] == receipt["instrumented_exe_sha256"]
        or not receipt["build_command"]
        or not receipt["rustc"]
    ):
        raise ValueError("invalid probe binding")
    return dict(receipt, binding_sha256=digest(folder / "binding.json"), source=source)


def check_match(score, probe):
    if score["engine"] != "splot" or score["packets"] > events.CAP:
        raise ValueError("Splot diagnostic packet cap or unsupported encoder")
    if probe["exe_sha256"] != score["exe_sha256"] or (
        score.get("source_sha") and probe["revision"] != score["source_sha"]
    ):
        raise ValueError("probe does not match scored executable revision")


def recorded_point(folder):
    params = load(folder / "requested.json")
    if params["split"] != "dev" or params["engine"] != "splot":
        raise ValueError("use a verified timing plan for non-development inputs")
    path = Path(params["source"]).resolve()
    verify_input(path, params["input_sha256"])
    binary_sha = digest(campaign.tool(params["binary"]))
    # A quiet development command still records --two-pass in argv. Its traced repeats
    # must independently prove all analysis counts and the boundary before pass two.
    score = native.verify_score(
        folder, params, campaign.y4m(path), binary_sha, {}, require_logs=bool(params.get("audit"))
    )
    return params, score


def command(job, score, probe):
    check_match(score, probe)
    native.check_job(job)
    (cmd,) = campaign.commands(
        probe["probe"], dict(job, audit=False), Path(job["source"]).resolve(), score
    )
    return cmd


def sample(folder, score, point, argv):
    proc = load(folder / "encode1.json")
    if (
        point["process"] != proc
        or proc["argv"] != argv
        or point["ivf_sha256"] != score["ivf_sha256"]
    ):
        raise ValueError("mismatched probe receipt, command or IVF")
    trace = folder / "latency.csv"
    verify_input(trace, point["trace_sha256"])
    return events.reduce_trace(trace, score, folder.parents[1] / "out.ivf", point["clock"], proc)


def replay(folder, job, score):
    raw = folder / "latency.raw"
    request = load(raw / "request.json")
    verify_input(folder / "scored.json", request["scored_sha256"])
    verify_input(folder / "out.ivf", score["ivf_sha256"])
    probe = request["binding"]
    cmd = command(job, score, probe)
    if cmd != request["command"] or job.get("cpus", []) != request["cpus"]:
        raise ValueError("stale diagnostic request")
    observations, hashes = [], {}
    issues = set()
    for name in TRIALS:
        root = raw / name
        point = load(root / "trial.json")
        argv = cmd
        if request["cpus"]:
            binary = point["process"]["argv"][0]
            if Path(binary).name != "taskset":
                raise ValueError("missing diagnostic affinity")
            argv = [binary, "-c", ",".join(map(str, request["cpus"]))] + cmd
        if name == "warmup":
            first = point["before"]
        for key in ("before", "after"):
            issues.update(host.drift(first, point[key]))
            issues.update(host.missing(request["host"], point[key]))
        observations.append(sample(root, score, point, argv))
        hashes[name] = digest(root / "trial.json")
    summary = events.summarize(score, observations)
    summary["measurement_gaps"].extend(sorted(issues))
    return dict(
        summary,
        schema=1,
        trial_sha256=hashes,
        request_sha256=digest(raw / "request.json"),
        instrumented_exe_sha256=probe["instrumented_exe_sha256"],
        scored_sha256=request["scored_sha256"],
        trials=observations,
    )


def run_trial(folder, score, cmd, job, probe):
    folder.mkdir()
    cpus = job.get("cpus", [])
    if cpus and len(cpus) != score["threads"]:
        raise ValueError("CPU budget differs from scored encoder")
    verify_input(cmd[0], probe["instrumented_exe_sha256"])
    row = {"started": native.now(), "before": host.conditions()}
    try:
        start = time.monotonic_ns()
        epoch = time.time_ns()
        proc = campaign.run(cmd, folder, "encode1", job.get("timeout", 1800), cpus)
        end = time.time_ns()
        elapsed = time.monotonic_ns() - start
        row.update(
            ended=native.now(),
            after=host.conditions(),
            process=proc,
            clock={
                "epoch_ns": epoch,
                "end_epoch_ns": end,
                "elapsed_ns": elapsed,
                "ticks_per_s": os.sysconf("SC_CLK_TCK"),
            },
        )
        stream = folder / "out.ivf"
        row["ivf_sha256"] = verify_input(stream, score["ivf_sha256"])
        row["trace_sha256"] = digest(folder / "latency.csv")
        # Reject malformed traces before starting another run.
        sample(folder, score, row, proc["argv"])
    except Exception as error:
        row["error"] = str(error)
        raise
    finally:
        campaign.write_json(folder / "trial.json", row)
    stream.unlink()


def diagnose(folder, job, score, probe, info):
    raw = folder / "latency.raw"
    output = folder / "latency.json"
    if output.exists() or raw.exists():
        raise ValueError("stale latency receipt or trial directory")
    cmd = command(job, score, probe)
    raw.mkdir()
    campaign.write_json(
        raw / "request.json",
        {
            "scored_sha256": score["scored_sha256"],
            "binding": probe,
            "host": info,
            "command": cmd,
            "cpus": job.get("cpus", []),
            "wrapper_sha256": digest(__file__),
            "reducer_sha256": digest(events.__file__),
        },
    )
    for name in TRIALS:
        run_trial(raw / name, score, cmd, job, probe)
    verify_input(job["source"], score["input_sha256"])
    verify_input(cmd[0], probe["instrumented_exe_sha256"])
    campaign.write_json(output, replay(folder, job, score))
    return load(output)


def points(args, info):
    if not args.plan_dir:
        if args.plan_sha256 or args.point:
            raise ValueError("point selection and plan lock require --plan-dir")
        job, score = recorded_point(args.scores)
        return [(args.scores, job, score)]
    verify_input(args.plan_dir / "plan.json", args.plan_sha256)
    plan = load(args.plan_dir / "plan.json")
    if plan["mode"] == "no-go":
        raise SystemExit("No-go recorded. No inputs opened.")
    verify_input(args.plan_dir / "campaign.json", plan["manifest_sha256"])
    manifest = load(args.plan_dir / "campaign.json")
    rows = native.prepare(plan, manifest, args.scores, info)
    names = {name for name, row in rows.items() if row["engine"] == "splot"}
    if args.point and not set(args.point).issubset(names):
        raise ValueError("unknown or non-Splot point")
    return [(args.scores / k, manifest["points"][k], rows[k]) for k in sorted(args.point or names)]


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("scores", type=Path)
    cli.add_argument("--binding", type=Path, action="append", default=[])
    cli.add_argument("--plan-dir", type=Path)
    cli.add_argument("--plan-sha256")
    cli.add_argument("--point", action="append")
    mode = cli.add_mutually_exclusive_group()
    mode.add_argument("--check-only", action="store_true")
    mode.add_argument("--audit", action="store_true")
    checkpoint.options(cli)
    args = cli.parse_args()
    full_run = args.plan_dir and not (args.point or args.audit or args.check_only)
    if (args.resume or args.restart_interrupted) and not full_run:
        raise ValueError("resume requires the full diagnostic plan")
    host.check_environment()
    info = host.inventory()
    jobs = points(args, info)
    probes = [binding(p) for p in args.binding]
    by_sha = {p["exe_sha256"]: p for p in probes}
    if not jobs or len(by_sha) != len(probes):
        raise ValueError("no diagnostic points or ambiguous probe bindings")
    for folder, job, score in jobs:
        if args.audit:
            if replay(folder, job, score) != load(folder / "latency.json"):
                raise ValueError("latency receipt disagrees with raw traces")
            print(folder, "audited")
        elif probes or not args.check_only:
            if score["exe_sha256"] not in by_sha:
                raise ValueError(f"{folder}: missing matching probe")
            probe = by_sha[score["exe_sha256"]]
            if job["split"] == "sealed":
                host.require_native(probe["probe"], info["os"])
            command(job, score, probe)
    if args.check_only or args.audit:
        print(len(jobs), "points checked, no encodes")
        return
    if not args.resume:
        for folder, _, _ in jobs:
            if (folder / "latency.raw").exists() or (folder / "latency.json").exists():
                raise ValueError(f"{folder}: stale diagnostic evidence, choose fresh points")
    if full_run:
        journal = checkpoint.Journal(
            args,
            args.scores,
            "diagnostic",
            info,
            probes=by_sha,
            scored={folder.name: row["scored_sha256"] for folder, _, row in jobs},
        )
    for folder, job, score in jobs:
        probe = by_sha[score["exe_sha256"]]
        if full_run:
            raw = folder / "latency.raw"
            receipt = folder / "latency.json"
            last = raw / TRIALS[-1] / "trial.json"
            if (
                journal.pending(folder.name, receipt)
                and last.is_file()
                and "trace_sha256" in load(last)
            ):
                verify_input(job["source"], score["input_sha256"])
                verify_input(probe["probe"], probe["instrumented_exe_sha256"])
                campaign.write_json(receipt, replay(folder, job, score))
            with journal.unit(folder.name, [raw, receipt], receipt) as fresh:
                if fresh:
                    summary = diagnose(folder, job, score, probe, info)
                else:
                    summary = replay(folder, job, score)
                    if summary != load(receipt) or load(raw / "request.json")["binding"] != probe:
                        raise ValueError("changed diagnostic receipt or probe")
        else:
            summary = diagnose(folder, job, score, probe, info)
        print(folder, summary["runtime_simd"], summary["measurement_gaps"], flush=True)


if __name__ == "__main__":
    with checkpoint.lock():
        main()
