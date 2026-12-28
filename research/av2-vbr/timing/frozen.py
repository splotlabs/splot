# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Map the reviewed #3222 title register to timing settings without opening footage."""

import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "bench"))
import measure
import smoke
from qualification import manifest
from report import extra_points

BASE = "abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a"
ORACLE = "01803db6afa5a0616702a3814fc5934ab9e99adf"
FIELDS = (
    "title_id",
    "input_sha256",
    "split",
    "suite",
    "class",
    "width",
    "height",
    "depth",
    "fps",
    "frames",
    "chroma",
    "full_range",
)


def title_register(plan, check_staging):
    if plan["mode"] != "frozen" or plan["base_sha"] != BASE or plan["candidate_sha"] == BASE:
        raise ValueError("unapproved freeze or incorrect stock revision")
    if not re.fullmatch("[0-9a-f]{64}", plan["sealed_sha256"]):
        raise ValueError("missing frozen manifest digest")
    stocks = [b for b in plan["builds"].values() if b["revision"] == BASE]
    if not stocks or plan["tool_hashes"]["scorer_sha256"] not in {
        b["binary_sha256"] for b in stocks
    }:
        raise ValueError("scorer differs from frozen stock")
    path = Path(plan["sealed_file"])
    report = manifest.validate(path, Path(stocks[0]["checkout"]), expect=plan["sealed_sha256"])
    if check_staging:
        staging = json.loads(
            Path(plan["staging_file"]).read_text(), object_pairs_hook=manifest.unique
        )
        if staging != dict(report, verified_y4m=report["titles"]):
            raise ValueError("missing, incomplete or stale Y4M staging evidence")
    raw = path.read_bytes()
    if hashlib.sha256(raw).hexdigest() != report["manifest_sha256"]:
        raise ValueError("title register changed during validation")
    entries = json.loads(raw, object_pairs_hook=manifest.unique)["titles"]
    return {entry["title_id"]: entry for entry in entries}


def sources():
    """Portable identities of the scripts used on both machines."""
    bench = ROOT / "bench" if (ROOT / "bench/campaign.py").is_file() else ROOT
    files = [
        bench / name
        for name in (
            "campaign.py",
            "report.py",
            "build-score.sh",
            "frame_score.rs",
        )
    ]
    files.extend(
        [Path(measure.__file__), Path(smoke.__file__), Path(manifest.__file__), manifest.HISTORY]
    )
    files.extend(p for p in Path(__file__).parent.glob("*.py") if not p.name.startswith("test_"))
    return {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in sorted(files)}


def parameters(plan, title):
    root = Path(plan["media_root"])
    if not root.is_absolute():
        raise ValueError("use an absolute staging root")
    return dict({key: title[key] for key in FIELDS}, source=str(root / title["source"]))


def expand(profile):
    """Expand a compact metadata-only recipe before calculating its independent lock."""
    titles = title_register(profile, check_staging=False)
    settings = profile["settings"]
    if not settings or any(not re.fullmatch("[a-zA-Z0-9_-]+", k) for k in settings):
        raise ValueError("missing or invalid setting names")
    midpoints = set(profile.get("midpoints_for", []))
    if not midpoints.issubset(titles):
        raise ValueError("unknown title requested for midpoint grid")
    jobs, pairs = {}, []
    for index, (key, title) in enumerate(titles.items()):
        targets = title["targets_kbps"]
        if key in midpoints:
            targets = sorted(targets + extra_points(targets))
        for rate in targets:
            names = {}
            for label, config in settings.items():
                name = f"t{index:02d}-{label}-{rate}"
                names[label] = name
                jobs[name] = dict(
                    config, **parameters(profile, title), setting=label, target_kbps=rate
                )
            pairs.extend([names[a], names[b]] for a, b in profile["comparisons"])
    plan = {
        k: v for k, v in profile.items() if k not in ("settings", "comparisons", "midpoints_for")
    }
    plan.update(points=jobs, pairs=pairs)
    check_grid(plan, jobs, titles)
    return plan


def check_grid(plan, jobs, titles):
    covered = set()
    roles = {}
    required = {key: set(title["targets_kbps"]) for key, title in titles.items()}
    if not required or any(len(rates) != 4 for rates in required.values()):
        raise ValueError("need four distinct registered targets per title")
    curves = {}

    def record(curve, rate):
        seen = curves.setdefault(curve, set())
        if rate in seen:
            raise ValueError("duplicate setting or comparison for title and target")
        seen.add(rate)

    for name, job in jobs.items():
        key = job["title_id"]
        rate = job["target_kbps"]
        if key not in titles:
            raise ValueError(f"{name}: unapproved title")
        title = titles[key]
        for field, value in parameters(plan, title).items():
            if type(job.get(field)) is not type(value) or job[field] != value:
                raise ValueError(f"{name}: sealed title mismatch for {field}")
        targets = title["targets_kbps"]
        if type(rate) is not int or rate not in targets + extra_points(targets):
            raise ValueError(f"{name}: invalid sealed rate")
        # A midpoint selects the whole denser ladder for every arm on this title.
        if rate not in targets:
            required[key].update(extra_points(targets))
        record((key, job["setting"]), rate)
        revision = plan["builds"][job["binary"]]["revision"]
        roles[name] = (job["engine"], revision, job["passes"])
    for a, b in plan["pairs"]:
        first, second = jobs[a], jobs[b]
        if any(first[k] != second[k] for k in ("title_id", "target_kbps", "keyint")):
            raise ValueError("cross-title, rate or key interval mismatch")
        record((first["title_id"], first["setting"], second["setting"]), first["target_kbps"])
        if roles[b] == ("splot", plan["candidate_sha"], 2):
            covered.add((first["title_id"], first["target_kbps"], roles[a]))
    for curve, rates in curves.items():
        targets = required[curve[0]]
        if len(targets) not in (4, 7) or rates != targets:
            raise ValueError(f"{curve}: incomplete registered target grid")
    expected = {
        (key, rate, ("splot", BASE, count))
        for key, targets in required.items()
        for rate in targets
        for count in (1, 2)
    }
    if not expected.issubset(covered):
        raise ValueError("missing stock vs candidate controls or reversed primary comparison")
    if set(jobs) != {name for pair in plan["pairs"] for name in pair}:
        raise ValueError("incomplete comparison coverage for registered settings")


def audit_grid(plan, jobs):
    """Reconstruct only the public cells and numeric constraints from archived points."""
    cells = {manifest.cell_key(row): row for row in manifest.cells()}
    titles = {}
    for job in jobs.values():
        key = job["title_id"]
        if key in titles:
            continue
        expected = cells.pop(manifest.cell_key(job), None)
        if expected is None:
            raise ValueError("duplicate or unknown sealed cell")
        title = {k: job[k] for k in FIELDS}
        title.update(expected)
        title["source"] = str(Path(job["source"]).relative_to(plan["media_root"]))
        titles[key] = title
    if cells or len({t["input_sha256"] for t in titles.values()}) != len(titles):
        raise ValueError("incomplete or duplicated archived title grid")
    check_grid(plan, jobs, titles)
