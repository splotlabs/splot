# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Serial speed screening against stock, on development titles only."""

import argparse
import fcntl
import itertools
import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "timing"))
sys.path.insert(0, str(ROOT if (ROOT / "campaign.py").is_file() else ROOT / "bench"))

import campaign
import host
import native
import pilot
from measure import digest, verify_input
from report import extra_points
from smoke import SAMPLES

import match
import separate

# These identify the original cloud builds. Rebuilds require distinct, reviewed receipts.
TOOLS = {
    "scorer_sha256": "652995c60f80fc9f89bce9de602060b02ccbecb29e2f9be140d6ba6559f71fd4",
    "avmdec_sha256": "b027e8673866d34180b88b3de76eafdda74a5625fce7efcda06d809713105e82",
    "frame_score_sha256": "0af15c06660e6e922bda8af11a5676dfedf8208ef8b0c53e5492f3644f6d3610",
}
SVT = "3864e443b70b4669d591078865617641ad4833c3"
SVT_BIN = "6ca8dd8b6aaf1bc178e2fb289cff3b1a87c7da6bde8cf6ff3ba83e3e9c9d4b66"
STRESS = [48, 96, 192, 384]
CAMERA = [250, 500, 1000, 2000]
INPUTS = {
    "moving": (SAMPLES["moving"], STRESS, 192, 128, 8, "420jpeg", 96, "30"),
    "zoom10": (SAMPLES["zoom10"], STRESS, 192, 128, 10, "420p10", 96, "30"),
    "BlueSky": (pilot.CAMERA["BlueSky"], CAMERA, 640, 360, 8, "420", 130, "25"),
}


def builds(args):
    registry = {
        "splot-stock": {
            "revision": native.frozen.BASE,
            "checkout": str(args.stock_repo.resolve()),
            "binary_sha256": TOOLS["scorer_sha256"],
            "build_command": "cargo build --release --locked -p splot-cli",
            "target_flags": "repository .cargo/config.toml x86-64-v3, default SIMD",
            "toolchain": "Rust 1.100.1",
        },
        "svtav2": {
            "revision": SVT,
            "checkout": str(args.svt_repo.resolve()),
            "binary_sha256": SVT_BIN,
            "build_command": (
                "cmake -S svtav2 -B svt-build -DCMAKE_BUILD_TYPE=Release "
                "-DBUILD_SHARED_LIBS=OFF -DBUILD_TESTING=OFF -DENABLE_AVX512=ON "
                "&& cmake --build svt-build -j1"
            ),
            "target_flags": "Release, static, AVX512 enabled",
            "toolchain": "GCC 14.2.0",
        },
    }
    if args.rival != "svt" and not args.all_builds:
        del registry["svtav2"]
    for engine, name in separate.BINARIES.items():
        if args.all_builds or engine == args.rival:
            registry[name] = separate.build(engine, args.upstream)
    return registry


def matrix(args):
    title = args.title
    sha, rates, width, height, depth, chroma, frames, fps = INPUTS[title]
    root = args.camera if title == "BlueSky" else args.inputs
    source = str((root / (title + ".y4m")).resolve())
    settings = separate.SETTINGS.get(args.rival, (5, 4, 3))
    if args.tier == "smoke":
        if args.pair:
            raise ValueError("the smoke ladder requires all registered operating points")
        configs = list(itertools.product(settings, range(10, 4, -1)))
        rates = [rates[1]]
    else:
        if not args.pair or len(args.pair) > 3 or len(set(args.pair)) != len(args.pair):
            raise ValueError("choose one to three distinct --pair rival:Splot settings")
        if not all(re.fullmatch(r"[1-9][0-9]?:(?:[5-9]|10)", pair) for pair in args.pair):
            raise ValueError("outside the registered preset sweep")
        configs = [tuple(map(int, pair.split(":"))) for pair in args.pair]
        if any(preset not in settings for preset, _ in configs):
            raise ValueError("outside the registered preset sweep")
        if args.tier == "dense":
            rates = sorted(rates + extra_points(rates))
    points, pairs = {}, []
    passes = (2, 1) if args.passes == "both" else (int(args.passes),)
    for count, rate, (rival, splot) in itertools.product(passes, rates, configs):
        names = []
        for engine, preset in ((args.rival, rival), ("splot", splot)):
            setting = f"{engine}-p{preset}-{count}p"
            name = f"{title}-{setting}-r{rate}"
            names.append(name)
            points[name] = {
                "engine": engine,
                "binary": separate.BINARIES.get(
                    engine, "svtav2" if engine == "svt" else "splot-stock"
                ),
                "preset": preset,
                "title_id": title,
                "class": "camera" if title == "BlueSky" else "synthetic",
                "split": "dev",
                "setting": setting,
                "source": source,
                "input_sha256": sha,
                "width": width,
                "height": height,
                "fps": fps,
                "frames": frames,
                "depth": depth,
                "chroma": chroma,
                "full_range": False,
                "target_kbps": rate,
                "passes": count,
                "keyint": 120,
                "threads": 1,
                "cpus": [args.cpu],
                "audit": True,
                "timeout": 1800 if title == "BlueSky" or engine == "avm" else 300,
                **({"lp": 1, "tune": 1} if engine == "svt" else {}),
                **({"content": "auto"} if engine == "splot" else {}),
            }
        pairs.append(names)
    plan = {
        "mode": "development",
        "host": "development",
        "budget": "1T",
        "cpus": [args.cpu],
        "tool_hashes": TOOLS,
        "builds": builds(args),
        "pairs": pairs,
    }
    plan["suite_sha256"] = native.suite_digest(plan, points)
    return plan, {
        "tools": dict(pilot.TOOLS, timeout=300 if title == "BlueSky" else 90),
        "points": points,
    }


def prepare(args):
    """Write the full frozen request without touching a binary, checkout or input."""
    plan, manifest = matrix(args)
    name = f"{args.title}-{args.tier}-{args.passes}-{plan['suite_sha256'][:12]}"
    dest = args.out / name
    dest.mkdir(parents=True, exist_ok=True)
    jobs = manifest["points"]

    def command(job, audit):
        steps = campaign.commands(job["binary"], dict(job, audit=audit), job["source"], job)
        calls = [["taskset", "-c", str(args.cpu)] + cmd for cmd in steps]
        return calls[0] if len(calls) == 1 else calls

    commands = {
        name: {
            stage: command(job, audit) for stage, audit in (("quality", True), ("direct", False))
        }
        for name, job in jobs.items()
    }
    for file, data in (("campaign", manifest), ("commands", commands), ("plan", plan)):
        path = dest / f"{file}.json"
        if path.exists() and native.load(path) != data:
            raise ValueError(f"{path} changed, choose another root")
        if not path.exists():
            campaign.write_json(path, data)
        if file == "campaign":
            plan["manifest_sha256"] = digest(path)
    print(f"{dest} plan SHA-256 {digest(dest / 'plan.json')}")
    print(
        f"{len(jobs)} quality jobs, {len(plan['pairs'])} comparisons, "
        f"{0 if args.quality_only else len(jobs)} additional direct trials",
        flush=True,
    )
    return dest, plan, manifest


def costs(folder, job, score, direct, machine):
    receipt = native.load(folder / ("trial.json" if direct else "scored.json"))
    if receipt.get("error") or any(receipt[k] != score[k] for k in ("exe_sha256", "ivf_sha256")):
        raise ValueError("failed encode or different output")
    if direct:
        if score["point"] != receipt["point"]:
            raise ValueError("stale trial receipt")
        native.verify_processes(
            folder, dict(job, audit=False), dict(score, processes=receipt["processes"])
        )
        if host.drift(receipt["before"], receipt["after"]):
            raise ValueError("thermal or scheduler drift")
        score["diagnostic_gaps"].extend(
            sorted(
                {
                    gap
                    for side in ("before", "after")
                    for gap in host.missing(machine, receipt[side])
                }
            )
        )
    processes = receipt["processes"]
    logs = campaign.read_pass_logs(folder, job["engine"], len(processes))
    stats = folder / "pass.log"
    size = stats.stat().st_size if stats.exists() else 0
    if stats.exists() != bool(size) or bool(receipt["stats_sha256"]) != bool(size):
        raise ValueError("unexpected pass statistics file or digest")
    if stats.exists():
        verify_input(stats, receipt["stats_sha256"])
    if size != receipt["analysis_bytes"] or bool(size) != (
        job["engine"] != "splot" and job["passes"] == 2
    ):
        raise ValueError("stale or absent pass statistics")
    campaign.check_passes(job["engine"], job["passes"], logs, size, audit=not direct)
    if size and job["engine"] == "nyav2":
        campaign.verify_nyav2(stats, job["frames"], logs[0])
    for field in ("wall_s", "cpu_s", "peak_kib"):
        combine = max if field == "peak_kib" else sum
        if receipt[field] != combine(p[field] for p in processes) or not native.positive(
            receipt[field]
        ):
            raise ValueError("process cost mismatch")
        score[field] = receipt[field]
    if len(processes) == 2:
        score["passes_cost"] = [
            {field: p[field] for field in ("wall_s", "cpu_s", "peak_kib")} for p in processes
        ]
    if not direct:
        for k in ("qmin", "qmax", "q1_count", "implicit", "show_existing", "quantized"):
            score[k] = receipt.get(k)
    score["analysis_bytes"] = size
    score["timing"] = "direct-single" if direct else "audited-single"
    if not direct or job["engine"] != "splot":
        if job["engine"] in separate.BINARIES:
            effective = separate.effective(job, logs, score["payload_bits"])
        else:
            (log,) = logs
            effective = match.effective(job, log, score["payload_bits"])
        if direct and effective != score["effective"]:
            raise ValueError("effective settings differ between quality and timing")
        score["effective"] = effective


def execute(args, dest, plan, manifest):
    if any(k.startswith("SPLOT_RND_") or k == "SPLOT_OBSERVE" for k in os.environ):
        raise ValueError("private experiment settings in environment")
    machine = host.inventory()
    if machine["os"] != "Linux":
        raise ValueError("this cloud screening plan requires Linux CPU affinity")
    native.validate_manifest(plan, manifest, machine)
    jobs = manifest["points"]
    job = next(iter(jobs.values()))
    source = Path(job["source"])
    verify_input(source, job["input_sha256"])
    meta = campaign.y4m(source)
    if any(job[k] != v for k, v in meta.items()):
        raise ValueError("unexpected source metadata")
    if args.mode == "check":
        print("Verified source, builds, tools and placement. No jobs ran.")
        return
    root = args.out
    context = {
        "machine": machine,
        "cpus": plan["cpus"],
        "builds": plan["builds"],
        "tool_hashes": TOOLS,
        "oracle": native.frozen.ORACLE,
        "harness": native.frozen.sources()
        | {
            "bracket": digest(__file__),
            "match": digest(match.__file__),
            "separate": digest(separate.__file__),
        },
    }
    identity = root / "context.json"
    if identity.exists():
        if native.load(identity) != context:
            raise ValueError("different host, tools or CPU placement, use a fresh root")
    elif args.mode == "run" and not any((root / k).exists() for k in ("scores", "trials")):
        campaign.write_json(identity, context)
    else:
        raise ValueError("missing run context")
    rows, failures = {}, {}
    if args.mode == "run":
        for kind in ("scores", "trials"):
            (root / kind).mkdir(exist_ok=True)
    output = dest / ("quality.json" if args.quality_only else "screen.json")
    for name, job in jobs.items():
        try:
            path, trial = root / "scores" / name, root / "trials" / name
            if args.mode == "run" and not path.exists():
                campaign.point(job, path, manifest["tools"])
            binary = plan["builds"][job["binary"]]
            score = native.verify_score(path, job, meta, binary["binary_sha256"], TOOLS)
            score.update(setting=job["setting"], source_sha=binary["revision"])
            costs(path, job, score, False, machine)
            if not args.quality_only:
                if args.mode == "run" and not trial.exists():
                    native.trial(trial, job, score)
                costs(trial, job, score, True, machine)
            rows[name] = score
            print(name, score["timing"], score["cpu_s"], score["wall_s"], score["keys"], flush=True)
        except (ValueError, KeyError, TypeError, OSError, TimeoutError) as err:
            failures[name] = str(err)
            print(name, "BLOCKED", err, flush=True)
        campaign.write_json(dest / "checkpoint.json", {"rows": rows, "failures": failures})
    verify_input(source, job["input_sha256"])
    report = match.report(plan, jobs, rows, failures)
    campaign.write_json(output, report)
    print(f"{output} SHA-256 {digest(output)}")
    if failures:
        raise SystemExit("Some points failed. See failures in the report.")


def options(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    cli.add_argument("--mode", choices=("plan", "check", "run", "report"), default="plan")
    cli.add_argument("--tier", choices=("smoke", "grid", "dense"), default="smoke")
    cli.add_argument("--title", choices=INPUTS, default="moving")
    cli.add_argument("--rival", choices=("svt", "avm", "nyav2"), default="svt")
    cli.add_argument(
        "--all-builds", action="store_true", help="pin all rivals so one root shares Splot points"
    )
    cli.add_argument("--pair", action="append", help="rival:Splot, up to three explicit pairs")
    cli.add_argument("--passes", choices=("1", "2", "both"), default="2")
    cli.add_argument("--quality-only", action="store_true", help="omit separate direct trials")
    cli.add_argument("--cpu", type=int, default=1)
    cli.add_argument("--inputs", type=Path, default=Path("/workspace/lab/data/inputs"))
    cli.add_argument("--camera", type=Path, default=Path("/workspace/runs/stock/camera"))
    cli.add_argument("--stock-repo", type=Path, default=Path("/workspace/task-3213/splot"))
    cli.add_argument("--svt-repo", type=Path, default=Path("/workspace/upstream/svtav2"))
    cli.add_argument("--upstream", type=Path, default=Path("/workspace/upstream"))
    args = cli.parse_args(argv)
    if args.cpu < 0:
        cli.error("negative CPU")
    return args


if __name__ == "__main__":
    args = options()
    # Share the lock with the serial A/A runner in this installation.
    with Path(native.__file__).open() as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        prepared = prepare(args)
        if args.mode != "plan":
            execute(args, *prepared)
