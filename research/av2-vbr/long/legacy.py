# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Registered development cases of #3215. Default mode checks inputs without running any jobs."""

import argparse
import contextlib
import csv
import json
import math
import os
import re
import statistics
import sys
from fractions import Fraction
from pathlib import Path

parent = Path(__file__).resolve().parents[1]
# Published scripts live in research/av2-vbr. Local experiments group them in bench.
sys.path.insert(0, str(parent if (parent / "campaign.py").is_file() else parent / "bench"))

import campaign
import measure
import pilot
import report

from legacy_sources import SOURCES, inspect

BASE = "abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a"
PIN = {
    "splot": "652995c60f80fc9f89bce9de602060b02ccbecb29e2f9be140d6ba6559f71fd4",
    "avmdec": "b027e8673866d34180b88b3de76eafdda74a5625fce7efcda06d809713105e82",
    "frame_score": "0af15c06660e6e922bda8af11a5676dfedf8208ef8b0c53e5492f3644f6d3610",
}
CASES = {
    # Title, prefixes, presets, requested kb/s. Scroll takes its rate from a stock CRF encode.
    "3199": ("SceneComposition", (130,), (8,), (135, 412)),
    "3186": ("Wikipedia", (130,), (8,), (700,)),
    "3094": ("Scroll", (96,), (8,), (None,)),
    "2775": ("Johnny", (180,), (8, 10), (1000,)),
    "3141": ("DrivingPOV", (33, 200), (8, 10), (2500,)),
}
RAW = ("ParkJoy", "SparksElevator", "RedKayak")
ROLES = {"ParkJoy": "calibration", "SparksElevator": "calibration", "RedKayak": "validation"}
DEFAULT = tuple(CASES) + RAW
ANCHORS = {"Scroll": (96, 8, 28), "Johnny": (180, 10, 30)}


def arguments(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    modes = cli.add_mutually_exclusive_group()
    modes.add_argument("--check-only", action="store_true", help="read-only audit, the default")
    modes.add_argument(
        "--prepare", action="store_true", help="cache generated and decoded Y4M only"
    )
    modes.add_argument("--run", action="store_true", help="prepare, encode and independently score")
    cli.add_argument("--inputs", type=Path, default=Path("/workspace/inputs"))
    cli.add_argument("--stock", type=Path, default=Path("/workspace/runs/stock"))
    cli.add_argument("--root", type=Path, default=Path("/workspace/runs/legacy"))
    cli.add_argument("--cases", default=",".join(DEFAULT))
    cli.add_argument("--raw-presets", type=pilot.numbers, default=[8])
    cli.add_argument("--passes", type=pilot.numbers, default=[1, 2])
    cli.add_argument(
        "--midpoints", action="store_true", help="add geometric midpoints for raw controls"
    )
    cli.add_argument("--drive-grid", action="store_true", help="also include the #3139 720p ladder")
    cli.add_argument(
        "--controls", action="store_true", help="include stock Johnny CRF30 and scroll CBR"
    )
    cli.add_argument("--arm", default="stock")
    cli.add_argument("--binary", default="splot-stock")
    cli.add_argument("--trace", action="store_true")
    cli.add_argument("--env", default="", help="comma-separated SPLOT_RND_* settings")
    args = cli.parse_args(argv)
    args.root, args.stock, args.inputs = (p.resolve() for p in (args.root, args.stock, args.inputs))
    args.cases = args.cases.split(",")
    for chosen, allowed in (
        (args.cases, DEFAULT),
        (args.passes, (1, 2)),
        (args.raw_presets, (5, 8, 10)),
    ):
        if not chosen or len(set(chosen)) != len(chosen) or not set(chosen).issubset(allowed):
            cli.error(f"nonempty unique selection required from {allowed}")
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]*", args.arm):
        cli.error("invalid arm")
    if args.trace and args.passes != [2]:
        cli.error("use --passes 2 for a joined trace")
    if args.arm == "stock" and (args.binary != "splot-stock" or args.trace or args.env):
        cli.error("choose a separate --arm for experiments")
    if args.controls and (args.arm != "stock" or 1 not in args.passes):
        cli.error("controls belong in a stock run with one pass enabled")
    env = {}
    for value in args.env.split(",") if args.env else []:
        key, _, arg = value.partition("=")
        if not re.fullmatch(r"SPLOT_RND_[A-Z0-9_]+", key) or not arg or key in env:
            cli.error("invalid experimental setting")
        env[key] = arg
    args.env = env
    for key in os.environ:
        if key.startswith("SPLOT_RND_") or key == "SPLOT_OBSERVE":
            cli.error(f"remove ambient {key} and use explicit settings")
    if any((p / ".git").exists() for p in (args.root, *args.root.parents)):
        cli.error("keep work files outside Git")
    if any((args.root / p).is_symlink() for p in ("_anchors", "_inputs", args.arm)):
        cli.error("work directories cannot be symlinks")
    return args


def bind_arm(args, hashes):
    folder = args.root / args.arm
    label = {
        "base": BASE,
        "binary": args.binary,
        "hashes": hashes,
        "trace": args.trace,
        "experiment": args.env,
    }
    if folder.exists():
        if read(folder / "arm.json") != label:
            raise ValueError(f"{args.arm}: tool or setting differs, use a separate --arm")
    elif args.run:
        folder.mkdir(parents=True)
        campaign.write_json(folder / "arm.json", label)


def matrix(args, rounded):
    for case in args.cases:
        if case in RAW:
            title, lengths, presets, rates = case, (130,), args.raw_presets, [250, 500, 1000, 2000]
            if args.midpoints:
                rates = sorted(rates + report.extra_points(rates))
        else:
            title, lengths, presets, rates = CASES[case]
        if title == "DrivingPOV" and args.drive_grid:
            rates = (1000, 2500, 5000, 10000)
        if title == "Scroll":
            rates = (rounded,)
        for n in lengths:
            for preset in presets:
                for rate in rates:
                    modes = [(p, "vbr") for p in args.passes]
                    if args.controls and title == "Scroll":
                        modes.append((1, "cbr"))
                    for passes, mode in modes:
                        key = 240 if title == "Scroll" else 120
                        stem = f"{title}{n}-{mode}-p{preset}-r{rate or 'CRF28'}"
                        yield {
                            "id": f"{stem}-{passes}p-k{key}-t1",
                            "case": case,
                            "title_id": title,
                            "purpose": ROLES.get(title, "legacy"),
                            "split": "cal" if ROLES.get(title) == "calibration" else "dev",
                            "frames": n,
                            "preset": preset,
                            "target_kbps": rate,
                            "keyint": key,
                            "threads": 1,
                            "passes": passes,
                            "mode": mode,
                        }


def read(path):
    return json.loads(path.read_text())


def payload(folder, data):
    return measure.ivf(
        folder / "out.ivf", data["frames"], Fraction(data["fps"]), (data["width"], data["height"])
    )[0]


def check_receipt(folder, row, params, exe):
    expected = dict(
        params,
        **campaign.y4m(Path(params["source"])),
        exe_sha256=exe,
        scorer_sha256=PIN["splot"],
        avmdec_sha256=PIN["avmdec"],
        frame_score_sha256=PIN["frame_score"],
    )
    for k, v in expected.items():
        if k not in row or row[k] != v:
            raise ValueError(f"{folder.name}: inconsistent {k}")
    measure.verify_input(folder / "out.ivf", row["ivf_sha256"])
    if not row.get("raw_sha256") or row["immediate"] + row["implicit"] != row["frames"]:
        raise ValueError("incomplete independent decode")
    bits = payload(folder, row)
    packets = read(folder / "packets.json")
    if packets != {"bits": bits, "pts": list(range(len(bits)))}:
        raise ValueError("stale packet data")
    measured = measure.rate_metrics(bits, Fraction(row["fps"]), row.get("target_kbps", 1))
    for k in ("payload_bits", "actual_kbps", "peak_bits", "p95_bits"):
        if row[k] != measured[k]:
            raise ValueError(f"{folder.name}: inconsistent {k}")
    for command in ("encode1", "inspect", "validate", "reference", "decode", "scores"):
        if read(folder / f"{command}.json")["exit"] != 0:
            raise ValueError(f"{folder.name}: failed {command}")
    campaign.check_passes(
        "splot",
        params["passes"],
        campaign.read_pass_logs(folder, "splot", 1),
        0,
        params.get("audit", False),
    )
    return bits


def rounded(bits, fps):
    return max(1, int(Fraction(sum(bits), len(bits) * 1000) * Fraction(fps) + Fraction(1, 2)))


def anchor(args, title, source, sha, tools):
    """Derive a single common target from the verified stock CRF stream, never from a candidate."""
    n, preset, crf = ANCHORS[title]
    k = 240 if title == "Scroll" else 120
    folder = args.root / "_anchors" / f"{title}-crf{crf}"
    if folder.is_symlink():
        raise ValueError("unexpected control symlink")
    params = {
        "source": str(source),
        "input_sha256": sha,
        "crf": crf,
        "mode": "crf",
        "preset": preset,
        "keyint": k,
        "frames": n,
        "content": "auto",
        "engine": "splot",
        "threads": 1,
        "passes": 1,
    }
    if folder.exists():
        row = read(folder / "anchor.json")
        bits = check_receipt(folder, row, params, PIN["splot"])
        if row["rounded_kbps"] != rounded(bits, row["fps"]):
            raise ValueError("wrong CRF reference rate")
        if row["diagnostics"] != diagnostics(folder, row, bits):
            raise ValueError("stale CRF diagnostic data")
        return row["rounded_kbps"]
    if not args.run:
        return None
    folder.mkdir(parents=True)
    data = campaign.y4m(source)
    cmd = [
        tools["splot"],
        "encode",
        str(source),
        "-o",
        "out.ivf",
        "--crf",
        str(crf),
        "--preset",
        str(preset),
        "--keyint",
        str(k),
        "--threads",
        "1",
        "--content",
        "auto",
        "--stats",
        "--progress",
        "off",
    ]
    proc = campaign.run(cmd, folder, "encode1", 3600)
    row = data | params
    bits = payload(folder, row)
    rate = rounded(bits, data["fps"])
    scores = campaign.score(folder, source, dict(row, target_kbps=rate), tools)
    for field in ("error_pct", "abs_error_pct", "budget_pct"):
        scores.pop(field)
    row.update(scores, rounded_kbps=rate, exe_sha256=PIN["splot"], processes=[proc])
    check_receipt(folder, row, params, PIN["splot"])
    row["diagnostics"] = diagnostics(folder, row, bits)
    campaign.write_json(folder / "anchor.json", row)
    return rate


def diagnostics(folder, row, bits):
    coded = measure.read_csv(folder / "encode1.stdout")
    if not coded or int(coded[0]["pts"]) != 0 or any(int(r["bits"]) < 0 for r in coded):
        raise ValueError("missing opening coded picture")
    total = sum(int(r["bits"]) for r in coded)
    if not 0 < total <= sum(bits):
        raise ValueError("inconsistent diagnostic coded bits")
    scores = measure.read_csv(folder / "scores.stdout")
    if (
        not scores
        or scores[-1]["kind"] != "video"
        or int(scores[-1]["index"]) != row["frames"]
        or any(r["kind"] != "frame" for r in scores[:-1])
        or [int(r["index"]) for r in scores[:-1]] != list(range(row["frames"]))
    ):
        raise ValueError("scores do not cover every display")
    frames = scores[:-1]
    rate = float(Fraction(total, 1000 * len(bits)) * Fraction(row["fps"]))
    info = {
        "coded_kbps": rate,
        "coded_bits": total,
        "payload_minus_coded": sum(bits) - total,
        "first_31_packet_bits": sum(bits[:31]),
        "first_31_coded_bits": sum(int(r["bits"]) for r in coded[:31]),
        "coded_bits_below_pts31": sum(int(r["bits"]) for r in coded if int(r["pts"]) < 31),
        "key_q": int(coded[0]["qp"]),
        "key_coded_bits": int(coded[0]["bits"]),
        "q1_pts": [int(r["pts"]) for r in coded if int(r["qp"]) == 1],
        "coded_psnr_y_cap60": statistics.fmean(min(60.0, float(r["psnr_y"])) for r in coded),
        "windows": [],
    }
    for start, stop in ((0, 1), (1, 17), (17, 33), (33, 65), (65, len(bits))):
        stop = min(stop, len(bits))
        if start >= stop:
            continue
        band = {"first": start, "last": stop - 1, "packet_bits": sum(bits[start:stop])}
        for metric in ("psnr_y", "xpsnr_y"):
            avg = statistics.fmean(float(r[metric]) for r in frames[start:stop])
            band[metric] = avg if math.isfinite(avg) else None
        info["windows"].append(band)
    if row["mode"] == "cbr":
        target = row["target_kbps"]
        level = target * 2000
        underflows = []
        for i, size in enumerate(bits):
            if size > level:
                underflows.append(i)
            level = min(target * 4000, max(0, level - size) + target * 1000 // 30)
        info["underflows"] = underflows
    return info


@contextlib.contextmanager
def settings(args, folder):
    env = args.env.copy()
    if args.trace:
        env["SPLOT_OBSERVE"] = str(folder / "trace.csv")
    try:
        os.environ.update(env)
        yield
    finally:
        for key in env:
            os.environ.pop(key, None)


def evaluate(args, spec, src, tools, exe):
    folder = args.root / args.arm / spec["id"]
    if folder.is_symlink():
        raise ValueError("unexpected point symlink")
    source, sha = src
    extra = ["--stats"]
    if spec["mode"] == "cbr":
        extra += ["--rc", "cbr", "--buffer", "4000", "--initial-buffer", "2000"]
    params = dict(
        spec,
        engine="splot",
        binary=args.binary,
        source=str(source),
        input_sha256=sha,
        audit=True,
        content="auto",
        trace=args.trace,
        experiment=args.env,
        extra=extra,
        timeout=10800,
    )
    if folder.exists():
        row = read(folder / "scored.json")
        status = "reuse"
    elif args.run:
        with settings(args, folder):
            row = campaign.point(params, folder, tools)
        status = "created"
    else:
        return {"status": "planned", "input_sha256": sha}
    bits = check_receipt(folder, row, params, exe)
    info = diagnostics(folder, row, bits)
    if spec["title_id"] == "Scroll":
        ref = read(args.root / "_anchors" / "Scroll-crf28" / "anchor.json")
        info["cap60_delta_vs_crf28"] = (
            info["coded_psnr_y_cap60"] - ref["diagnostics"]["coded_psnr_y_cap60"]
        )
    if args.trace:
        trace = pilot.summarize(folder)
        info["retries"] = trace["retries"]
        if args.run:
            campaign.write_json(folder / "trace.json", trace)
    if args.run:
        campaign.write_json(folder / "legacy.json", info)
    return {
        "status": status,
        "input_sha256": sha,
        "ivf_sha256": row["ivf_sha256"],
        "actual_kbps": row["actual_kbps"],
        "coded_kbps": info["coded_kbps"],
        **{
            k: row[k]
            for k in (
                "payload_bits",
                "error_pct",
                "abs_error_pct",
                "xpsnr_y",
                "xpsnr_611",
                "peak_bits",
                "p95_bits",
                "fps",
                "duration_s",
                "q1_count",
            )
        },
    }


def audit(args):
    results = {
        "base": BASE,
        "arm": args.arm,
        "trace": args.trace,
        "experiment": args.env,
        "sources": {},
        "tools": {},
        "controls": {},
        "points": [],
        "problems": [],
    }
    problems = results["problems"]
    tools, files = {}, {}
    for role, name in {**pilot.TOOLS, "encoder": args.binary}.items():
        try:
            path = campaign.tool(name)
            sha = measure.digest(path)
            if role in PIN and sha != PIN[role]:
                raise ValueError(f"unverified {role} build")
            tools[role] = path
            results["tools"][role] = sha
        except (ValueError, OSError) as exc:
            problems.append(str(exc))
    titles = [CASES[k][0] if k in CASES else k for k in args.cases]
    for title in titles:
        try:
            status, paths = inspect(title, args, tools.get("splot"), PIN["splot"])
            results["sources"][title] = status
            files[title] = paths
        except (OSError, ValueError, KeyError) as exc:
            label = "missing" if isinstance(exc, FileNotFoundError) else "invalid"
            results["sources"][title] = {"status": label, "source": SOURCES[title].name}
            problems.append(f"{title}: {exc}")
    if not problems:
        try:
            bind_arm(args, results["tools"])
        except (OSError, ValueError) as exc:
            problems.append(f"arm: {exc}")
    if not problems and (args.prepare or args.run):
        for title in titles:
            if not files[title]:
                status, paths = inspect(title, args, tools["splot"], PIN["splot"], prepare=True)
                results["sources"][title] = status
                files[title] = paths
    for title, (n, preset, crf) in ANCHORS.items():
        if title not in titles or (title == "Johnny" and not args.controls):
            continue
        rate = None
        if not problems and files.get(title):
            try:
                rate = anchor(args, title, *files[title][n], tools)
            except (OSError, ValueError, KeyError) as exc:
                problems.append(f"{title} control: {exc}")
        results["controls"][title] = {"preset": preset, "crf": crf, "rounded_kbps": rate}
    rate = results["controls"].get("Scroll", {}).get("rounded_kbps")
    for spec in matrix(args, rate):
        title = spec["title_id"]
        if problems:
            state = {"status": "blocked"}
        elif not files[title]:
            state = {"status": "needs-source-preparation"}
        elif spec["target_kbps"] is None:
            state = {"status": "needs-stock-crf28"}
        else:
            try:
                state = evaluate(
                    args, spec, files[title][spec["frames"]], tools, results["tools"]["encoder"]
                )
            except (OSError, ValueError, KeyError) as exc:
                state = {"status": "invalid"}
                problems.append(f"{spec['id']}: {exc}")
        results["points"].append(spec | state)
        if args.run and not problems:
            print(spec["id"], state["status"], state["actual_kbps"], file=sys.stderr, flush=True)
    if args.run and not problems:
        arm = args.root / args.arm
        campaign.write_json(arm / "last-run.json", results)
        rows = results["points"]
        with (arm / "last-run.csv").open("w", newline="") as stream:
            writer = csv.DictWriter(stream, fieldnames=rows[0].keys())
            writer.writeheader()
            writer.writerows(rows)
    return results


def main():
    try:
        receipt = audit(arguments())
        print(json.dumps(receipt, indent=2, allow_nan=False))
        return 2 if receipt["problems"] else 0
    except (OSError, ValueError, KeyError, TimeoutError) as exc:
        print(f"Stopped: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
