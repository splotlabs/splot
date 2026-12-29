# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Cloud experiment settings and isolated, hash-bound two-pass controls."""

import os
from contextlib import contextmanager
from pathlib import Path

from pilot import CAMERA, SAMPLES

REVISION = "a6873d4a2fa547554641dae2aa260d8e884daff9"
BINARY = "splot-rnd2"
SHA = "9bf1c38d9004ff16a3e301f2e1a3d19bcdb07852f4508c13bad774783e1fcda3"

POLICIES = {
    "one": {},
    "stock": {},
    "noquality": {"METRICS": "off"},
    "align": {"PLAN": "aligned"},
    "fast": {"PLAN": "aligned", "PRESET": "10"},
    "fast_full": {"PLAN": "aligned", "PRESET": "10", "SCALE": "full"},
    "full": {"PLAN": "aligned", "SCALE": "full"},
    "look": {"PLAN": "aligned", "ANALYSIS": "lookahead"},
    "prior": {"PLAN": "aligned", "ANALYSIS": "prior"},
    "prior_full": {"PLAN": "aligned", "ANALYSIS": "prior", "SCALE": "full"},
    "depth": {"PLAN": "aligned", "Q": "depth"},
    "target": {"PLAN": "aligned", "Q": "bpp"},
    "damped": {"PLAN": "aligned", "Q": "damped"},
    "noise": {"TPL": "noise"},
    "neutral": {"TPL": "neutral"},
    "half": {"TPL": "half"},
    "uniform": {"WEIGHTS": "uniform"},
    "account": {"ALLOC": "book"},
}
TITLE_HASH = {**SAMPLES, **CAMERA}


def job(root, title, arm, preset, rate, keyint, cpu):
    if (
        arm not in POLICIES
        or title not in TITLE_HASH
        or preset not in (5, 8, 10)
        or rate
        not in ([250, 354, 500, 707, 1000, 1414, 2000] if title in CAMERA else [48, 96, 192, 384])
        or keyint not in (120, 240)
        or cpu < 0
    ):
        raise ValueError("unregistered experimental point")
    return {
        "point": arm,
        "title_id": title,
        "input_sha256": TITLE_HASH[title],
        "source": str((Path(root) / f"{title}.y4m").resolve()),
        "split": "dev",
        "engine": "splot",
        "binary": BINARY,
        "experiment": {"SPLOT_RND_" + k: v for k, v in POLICIES[arm].items()},
        "passes": 1 if arm == "one" else 2,
        "threads": 1,
        "cpus": [cpu],
        "preset": preset,
        "keyint": keyint,
        "target_kbps": rate,
        "audit": True,
        "timeout": 1800,
    }


@contextmanager
def policy(point):
    if any(key.startswith("SPLOT_RND_") or key == "SPLOT_OBSERVE" for key in os.environ):
        raise ValueError("unexpected inherited experimental parameters")
    expected = job(
        Path(point["source"]).parent,
        point["title_id"],
        point["point"],
        point["preset"],
        point["target_kbps"],
        point["keyint"],
        point["cpus"][0],
    )
    if point != expected:
        raise ValueError("changed experimental settings")
    try:
        os.environ.update(point["experiment"])
        yield
    finally:
        for key in point["experiment"]:
            os.environ.pop(key, None)
