# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Score and verify each locked campaign point with restartable checkpoints."""

import argparse
from pathlib import Path

import checkpoint
import host
import native
from native import campaign, load, verify_input


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("plan_dir", type=Path)
    cli.add_argument("--plan-sha256", required=True)
    checkpoint.options(cli)
    args = cli.parse_args()
    plan_path = args.plan_dir / "plan.json"
    verify_input(plan_path, args.plan_sha256)
    plan = load(plan_path)
    if plan["mode"] == "no-go":
        raise SystemExit("No-go recorded. No inputs opened.")
    manifest_path = args.plan_dir / "campaign.json"
    verify_input(manifest_path, plan["manifest_sha256"])
    manifest = load(manifest_path)
    info = host.inventory()
    tools = native.validate_manifest(plan, manifest, info)
    output = args.plan_dir / "scores"
    if not args.resume:
        output.mkdir()
    journal = checkpoint.Journal(args, output, "score", info)
    for name, params, meta, build in native.verified_jobs(plan, manifest):
        folder = output / name
        with journal.unit(name, [folder], folder / "scored.json") as fresh:
            if fresh:
                campaign.point(params, folder, manifest["tools"])
            row = native.verify_score(folder, params, meta, build["binary_sha256"], tools)
        print(
            name, "scored" if fresh else "verified", row["actual_kbps"], row["xpsnr_y"], flush=True
        )


if __name__ == "__main__":
    with checkpoint.lock():
        main()
