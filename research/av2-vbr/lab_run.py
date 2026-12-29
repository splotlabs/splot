# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Isolated cloud R&D trials. Experimental policies are ineligible for native qualification."""

import argparse
import os
import sys
from fractions import Fraction
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str((ROOT if (ROOT / "timing").is_dir() else ROOT.parent) / "timing"))

import audit
import checkpoint
import events
import fronts
import host
import latency
import native
from native import campaign, load

import lab_probe
import lab_settings as settings
from measure import digest, ivf, rate_metrics, verify_input
from pilot import TOOLS


def configuration(root, title, preset, rate, keyint, names, cpu):
    pairs = [p.split(":") for p in names]
    if (
        not pairs
        or any(len(pair) != 2 or pair[0] == pair[1] for pair in pairs)
        or len(names) != len(set(names))
    ):
        raise ValueError("use distinct pairs")
    jobs = {a: settings.job(root, title, a, preset, rate, keyint, cpu) for p in pairs for a in p}
    if cpu not in os.sched_getaffinity(0):
        raise ValueError("CPU unavailable")
    verify_input(campaign.tool(settings.BINARY), settings.SHA)
    verify_input(next(iter(jobs.values()))["source"], settings.TITLE_HASH[title])
    tools = {k: digest(campaign.tool(v)) for k, v in TOOLS.items()}
    return {
        "role": "untraced cloud development only",
        "jobs": jobs,
        "pairs": pairs,
        "source_sha": settings.REVISION,
        "exe_sha256": settings.SHA,
        "tools": tools,
        "host": host.inventory(),
        "harness": native.frozen.sources()
        | {Path(m.__file__).name: digest(m.__file__) for m in (settings, lab_probe)}
        | {"lab_run.py": digest(__file__)},
    }


def verify_point(folder, job, tools):
    path = folder / "scored.json"
    score = load(path)
    source = Path(job["source"])
    required = {
        **job,
        **campaign.y4m(source),
        "exe_sha256": settings.SHA,
        "scorer_sha256": tools["splot"],
        "frame_score_sha256": tools["frame_score"],
        "avmdec_sha256": tools["avmdec"],
    }
    if any(score.get(k) != v for k, v in required.items()) or score.get("trace"):
        raise ValueError("experimental job mismatch")
    if len(score["processes"]) != 1 or score["analysis_bytes"] or (folder / "pass.log").exists():
        raise ValueError("unexpected external statistics")
    native.verify_processes(folder, job, score)
    logs = campaign.read_pass_logs(folder, "splot", 1)
    campaign.check_passes("splot", job["passes"], logs, 0, audit=True)
    file = folder / "out.ivf"
    verify_input(file, score["ivf_sha256"])
    fps = Fraction(score["fps"])
    bits, pts = ivf(file, score["frames"], fps, (score["width"], score["height"]))
    native.verify_quality(folder, score, bits, pts)
    for k, v in rate_metrics(bits, fps, job["target_kbps"], score["frames"]).items():
        if k == "budget_pct":
            v = {str(key): value for key, value in v.items()}
        if score.get(k) != v:
            raise ValueError(f"{job['point']}: payload mismatch {k}")
    if not all(fronts.positive(score.get(k)) for k in ("xpsnr_y", "xpsnr_611", "worst_s_y")):
        raise ValueError("missing or nonfinite quality")
    return {
        **{k: score[k] for k in native.KEYS + native.OUTPUT},
        "executable": campaign.tool(job["binary"]),
        "source": job["source"],
        "source_sha": settings.REVISION,
        "point": job["point"],
        "experiment": job["experiment"],
        "scored_sha256": digest(path),
    }


def sample_latency(folder, job, score, binding, info, fresh):
    probe = latency.binding(binding)
    latency.check_match(score, probe)
    if probe["source"].get("lab_script_sha256") != digest(lab_probe.__file__):
        raise ValueError("unexpected instrumentation")
    raw = folder / "latency.raw"
    (cmd,) = campaign.commands(probe["probe"], dict(job, audit=False), Path(job["source"]), score)
    request = {
        "probe": probe,
        "experiment": job["experiment"],
        "cpus": job["cpus"],
        "scored_sha256": score["scored_sha256"],
        "command": cmd,
    }
    if fresh:
        raw.mkdir()
        campaign.write_json(raw / "policy.json", request)
    if load(raw / "policy.json") != request:
        raise ValueError("latency policy changed")
    observations, hashes, gaps = [], {}, set()
    for trial in latency.TRIALS:
        path = raw / trial
        if fresh:
            with settings.policy(job):
                latency.run_trial(path, score, cmd, job, probe)
        values = load(path / "trial.json")
        hashes[trial] = digest(path / "trial.json")
        if trial == "warmup":
            first = values["before"]
        for key in ("before", "after"):
            gaps.update(host.drift(first, values[key]))
            gaps.update(host.missing(info, values[key]))
        taskset = values["process"]["argv"][0]
        if Path(taskset).name != "taskset":
            raise ValueError("missing CPU placement")
        argv = [taskset, "-c", str(job["cpus"][0]), *cmd]
        observations.append(latency.sample(path, score, values, argv))
    out = events.summarize(score, observations)
    out["measurement_gaps"].extend(sorted(gaps))
    out.update(policy_sha256=digest(raw / "policy.json"), trial_sha256=hashes)
    return out


def attempt(folder, index, names, jobs, scores, info, fresh):
    if fresh:
        for phase in ("aa", "ab"):
            for order, side in fronts.schedule():
                name = names[int(phase == "ab" and side == "b")]
                path = folder / f"{index}-{phase}-{order}-{side}"
                with settings.policy(jobs[name]):
                    values = native.trial(path, jobs[name], scores[name])
                if phase == "aa" and (order, side) == (0, "a"):
                    first = values["before"]
                campaign.write_json(
                    path / "policy.json",
                    {
                        "point": name,
                        "experiment": jobs[name]["experiment"],
                        "trial_sha256": digest(path / "trial.json"),
                    },
                )
                if host.drift(first, values["before"]) or host.drift(first, values["after"]):
                    break
            else:
                result = native.measure_attempt(folder, index, names, jobs, scores, info, False)
                if result is None and phase == "aa":
                    continue
            break
    result = native.measure_attempt(folder, index, names, jobs, scores, info, False)
    if result is None:
        raise ValueError("partial attempt, retain and inspect")
    for path in folder.glob(f"{index}-*-*-*"):
        record = load(path / "trial.json")
        name = record["point"]
        expected = {
            "point": name,
            "experiment": jobs[name]["experiment"],
            "trial_sha256": digest(path / "trial.json"),
        }
        if load(path / "policy.json") != expected:
            raise ValueError("missing or altered policy receipt")
    return result


def paired(folder, names, jobs, scores, info, fresh):
    if fresh:
        folder.mkdir()
    history = []
    for index in range(3):
        data = attempt(folder, index, names, jobs, scores, info, fresh)
        record = folder / f"attempt-{index}.json"
        if fresh:
            campaign.write_json(record, data)
        if data != load(record):
            raise ValueError("altered trial series")
        history.append(data)
        if not data["faults"]:
            ab = data["ab"]
            sides = {
                side: {**scores[name], **ab[side]} for side, name in zip("ab", names, strict=True)
            }
            summary = fronts.compare(sides, ab)
            summary["attempts"] = history
            audit.check_pair(folder, names, scores, summary, jobs)
            break
    else:
        summary = {"attempts": history, "blocked": "no clean batch"}
    return dict(summary, names=names, role="development only")


def execute(args):
    folder = args.folder.resolve()
    run = configuration(
        args.inputs, args.title, args.preset, args.rate, args.keyint, args.pair, args.cpu
    )
    jobs = run["jobs"]
    if args.stage == "prepare":
        folder.mkdir(parents=True)
        campaign.write_json(folder / "settings.json", run)
        return
    if load(folder / "settings.json") != run:
        raise ValueError("workload, hardware or implementation changed")
    scores = {}
    for name, job in jobs.items():
        dest = folder / name
        if args.stage == "score" and not dest.exists():
            with settings.policy(job):
                campaign.point(job, dest, TOOLS)
        score = verify_point(dest, job, run["tools"])
        if args.stage == "score":
            print(
                name, score["actual_kbps"], score["xpsnr_y"], score["ivf_sha256"][:12], flush=True
            )
            continue
        path = dest / "experimental-latency.json"
        fresh = args.stage == "split" and not path.exists()
        report = sample_latency(dest, job, score, args.binding, run["host"], fresh)
        if fresh:
            campaign.write_json(path, report)
        if load(path) != report:
            raise ValueError("latency receipt changed")
        score["diagnostic"], score["diagnostic_gaps"] = fronts.diagnostic(score, report)
        scores[name] = score
        if args.stage == "split":
            print(name, report["pass1_wall_s"], report["pass2_wall_s"], flush=True)
    if args.stage in ("score", "split"):
        return
    blocked = 0
    for i, names in enumerate(run["pairs"]):
        left, right = [scores[k] for k in names]
        if any(left[k] != right[k] for k in native.KEYS):
            raise ValueError("different source, key spacing, topology or metric")
        path = folder / str(i)
        receipt = path / "pair.json"
        fresh = args.stage == "time" and not receipt.exists()
        result = paired(path, names, jobs, scores, run["host"], fresh)
        if fresh:
            campaign.write_json(receipt, result)
        if load(receipt) != result:
            raise ValueError("pair mismatch")
        blocked += int("blocked" in result)
        print(*names, result.get("blocked", result.get("ratios")), flush=True)
    if blocked:
        raise SystemExit(f"{blocked} paired comparisons blocked")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("folder", type=Path)
    cli.add_argument("stage", choices=["prepare", "score", "split", "time", "audit"])
    cli.add_argument("--binding", type=Path)
    cli.add_argument("--inputs", type=Path, required=True)
    cli.add_argument("--title", required=True)
    cli.add_argument("--preset", type=int, default=8)
    cli.add_argument("--rate", type=int, required=True)
    cli.add_argument("--keyint", type=int, default=120)
    cli.add_argument("--cpu", type=int, default=0)
    cli.add_argument("--pair", action="append", required=True)
    options = cli.parse_args()
    if options.stage in ("prepare", "score"):
        execute(options)
    else:
        if not options.binding:
            cli.error("missing experimental latency binding")
        with checkpoint.lock():
            execute(options)
