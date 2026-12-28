# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Materialize host-local campaign and timing manifests before any scoring."""

import argparse
from pathlib import Path

import frozen
import host
from native import campaign, digest, load, suite_digest, validate_manifest


def placement(info, profile, budget):
    cpus = []
    if info["os"] == "Linux":
        if budget == "all":
            cpus = info["online"]
        elif profile == "intel":
            for cpu in sorted(set(info["performance"]).intersection(info["allowed"])):
                if not set(cpus).intersection(info["siblings"][str(cpu)]):
                    cpus.append(cpu)
            cpus = cpus[: int(budget[0])]
        else:
            cpus = info["allowed"][: int(budget[0])]
    return host.placement(info, profile, budget, cpus), cpus


def configure(recipe, profile, budget, folder):
    if recipe["mode"] not in ("development", "frozen"):
        raise ValueError("no approved run")
    if recipe["mode"] == "frozen" and profile == "development":
        raise ValueError("no holdouts on development hardware")
    if recipe["mode"] == "frozen" and "settings" in recipe:
        recipe = frozen.expand(recipe)
    info = host.inventory()
    count, cpus = placement(info, profile, budget)
    plan = {key: value for key, value in recipe.items() if key not in ("points", "tools")}
    plan.update(cpus=cpus, host=profile, budget=budget)
    jobs = {k: dict(j, threads=count, cpus=cpus, audit=True) for k, j in recipe["points"].items()}
    common = suite_digest(plan, jobs)
    manifest = {"points": jobs, "tools": recipe["tools"]}
    validate_manifest(plan, manifest, info)
    folder.mkdir(parents=True)
    campaign.write_json(folder / "campaign.json", manifest)
    plan.update(manifest_sha256=digest(folder / "campaign.json"), suite_sha256=common)
    campaign.write_json(folder / "plan.json", plan)
    campaign.write_json(folder / "host.json", info)
    print("suite", common)
    print("plan", digest(folder / "plan.json"))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("recipe", type=Path)
    cli.add_argument("host", choices=("apple", "intel", "development"))
    cli.add_argument("budget", choices=("1T", "4T", "all"))
    cli.add_argument("folder", type=Path)
    args = cli.parse_args()
    configure(load(args.recipe), args.host, args.budget, args.folder)
