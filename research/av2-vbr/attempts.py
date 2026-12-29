# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Replay Splot retry counts separately from encoding costs. Reject any output change."""

import argparse
import csv
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str((ROOT if (ROOT / "timing").is_dir() else ROOT.parent) / "timing"))
import latency
import native
from native import campaign, digest, load, verify_input

import retry_probe


def counters(rows, sizes, data):
    if len(sizes) != data["frames"] or sum(sizes) != data["payload_bits"]:
        raise ValueError("packet length mismatch")
    display = set()
    current = None
    attempts = 0
    peak = 0
    wasted = 0
    rejected = 0
    last = -1
    used = [0] * len(sizes)
    for row in rows:
        index = int(row["display"])
        n = int(row["attempt"])
        bits = int(row["bits"])
        if (
            index in display
            or not 0 <= index < data["frames"]
            or int(row["coding"]) != len(display)
            or n != attempts
            or (attempts and index != current)
            or bits <= 0
            or bits % 8
            or not 0 <= int(row["q"]) <= (255 if data["depth"] == 8 else 303)
        ):
            raise ValueError("incomplete or out-of-order attempts")
        current = index
        if row["packet"] == "":
            if row["offset"] != "":
                raise ValueError("billed rejected attempt")
            rejected += 1
            wasted += bits
            attempts += 1
            continue
        packet = int(row["packet"])
        if (
            not 0 <= packet < len(sizes)
            or packet < last
            or int(row["offset"]) * 8 != used[packet]
            or used[packet] + bits > sizes[packet]
        ):
            raise ValueError("committed attempt outside packet or overlapping")
        last = packet
        used[packet] += bits
        peak = max(peak, attempts)
        attempts = 0
        display.add(index)
    remainder = [length - coded for length, coded in zip(sizes, used, strict=True)]
    if (
        attempts
        or not display
        or len(display) != data["coded"]
        or sum(x > 0 for x in remainder) != data["show_existing"]
    ):
        raise ValueError("missing coding or unexpected display-only data")
    return {
        "retries": rejected,
        "max_retries": peak,
        "discarded_bits": wasted,
        "display_bits": sum(remainder),
    }


def replay(folder, job, row):
    out = folder / "retry.raw"
    receipt = load(out / "request.json")
    verify_input(folder / "scored.json", row["scored_sha256"])
    data = load(folder / "scored.json")
    verify_input(out / "out.ivf", row["ivf_sha256"])
    verify_input(folder / "out.ivf", row["ivf_sha256"])
    probe = receipt["binding"]
    if (
        probe["source"]["role"] != "retry observations only"
        or probe["source"]["attempt_probe_sha256"] != digest(retry_probe.__file__)
        or receipt["scored_sha256"] != row["scored_sha256"]
        or probe["revision"] != probe["source"]["revision"]
    ):
        raise ValueError("unexpected attempt probe or changed source")
    argv = latency.command(job, row, probe)
    proc = load(out / "encode1.json")
    if job.get("cpus"):
        if Path(proc["argv"][0]).name != "taskset":
            raise ValueError("missing affinity")
        argv = [proc["argv"][0], "-c", ",".join(map(str, job["cpus"]))] + argv
    if proc["exit"] != 0 or proc["argv"] != argv:
        raise ValueError("failed attempt probe or incorrect command")
    sizes = load(folder / "packets.json")["bits"]
    path = out / "attempts.csv"
    if path.stat().st_size > 128 * 131072:
        raise ValueError("excessive trace size")
    with path.open(newline="") as stream:
        counts = counters(csv.DictReader(stream), sizes, data)
    return dict(
        counts, attempts_sha256=digest(path), retry_request_sha256=digest(out / "request.json")
    )


def capture(folder, job, row, probe):
    if probe["source"]["role"] != "retry observations only":
        raise ValueError("incorrect probe type")
    out = folder / "retry.raw"
    result = folder / "retries.json"
    if result.exists():
        counts = replay(folder, job, row)
        if load(result) != counts or load(out / "request.json")["binding"] != probe:
            raise ValueError("retry receipt mismatch")
        return counts
    argv = latency.command(job, row, probe)
    verify_input(argv[0], probe["instrumented_exe_sha256"])
    verify_input(job["source"], row["input_sha256"])
    out.mkdir()
    campaign.write_json(
        out / "request.json", {"scored_sha256": row["scored_sha256"], "binding": probe}
    )
    campaign.run(argv, out, "encode1", job.get("timeout", 1800), job.get("cpus", []))
    counts = replay(folder, job, row)
    campaign.write_json(result, counts)
    return counts


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binding", type=Path)
    source = cli.add_mutually_exclusive_group(required=True)
    source.add_argument("--dev", type=Path, nargs="+")
    source.add_argument("--plan", type=Path)
    cli.add_argument("--plan-sha256")
    args = cli.parse_args()
    probe = latency.binding(args.binding)
    if args.dev:
        for folder in args.dev:
            job, row = latency.recorded_point(folder)
            print(folder, capture(folder, job, row, probe), flush=True)
    else:
        verify_input(args.plan / "plan.json", args.plan_sha256)
        plan = load(args.plan / "plan.json")
        if plan["mode"] == "no-go":
            raise SystemExit("No-go recorded. No inputs opened.")
        verify_input(args.plan / "campaign.json", plan["manifest_sha256"])
        manifest = load(args.plan / "campaign.json")
        root = args.plan / "scores"
        rows = native.prepare(plan, manifest, root, native.host.inventory())
        matched = 0
        for name, row in rows.items():
            if row["engine"] == "splot" and row["exe_sha256"] == probe["exe_sha256"]:
                job = manifest["points"][name]
                print(name, capture(root / name, job, row, probe), flush=True)
                matched += 1
        if not matched:
            raise ValueError("probe did not match a scored binary")
