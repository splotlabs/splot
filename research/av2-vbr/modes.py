# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check actual TIP outputs and signaled qindex separately from committed controller decisions."""

import argparse
import json
import subprocess
from collections import Counter
from pathlib import Path

from campaign import tool
from measure import digest
from tables import save
from traces import load

INTRA = 64
TIP = 256


def join(headers, first, final):
    planned = sorted((r for r in final if r["kind"] != "Display"), key=lambda r: r["order"])
    coded = [h for h in headers if h.get("frame_header_core", {}).get("frame_type") is not None]
    if len(coded) != len(planned) or len(first) != len(final):
        raise ValueError("unmatched committed picture")
    supported = all("tip_diff" in x for x in first + final)
    if not supported and any("tip_diff" in x for x in first + final):
        raise ValueError("mixed trace versions")
    tips, qp = [], []
    for order, (h, r) in enumerate(zip(coded, planned, strict=True)):
        c = h["frame_header_core"]
        kind = r["kind"].lower()
        if kind == "inter" and r["flags"] & INTRA:
            kind = "intra_only"
        if (order, h["ivf_frame"]["index"], c["frame_type"]) != (
            r["order"],
            r["packet"],
            kind,
        ):
            raise ValueError("coding order, packet or type differs")
        tip = c.get("inter", {}).get("tip_frame_mode") == "as_output"
        q = c.get("quantization", {}).get("base_q_idx")
        if tip:
            if q is not None or kind != "inter":
                raise ValueError("unexpected quantized TIP output")
            tips.append(r["display"])
        elif q is None or q != r["q"]:
            raise ValueError(f"coded qindex {q} differs from controller {r['q']} at {order}")
        else:
            qp.append(q)
        if supported and tip != bool(r["flags"] & TIP):
            raise ValueError("incorrect committed TIP output")
    probe_tips, differences = None, None
    if supported:
        probe_tips = sum(bool(r["flags"] & TIP) for r in first)
        differences = 0
        for a, b in zip(first, final, strict=True):
            expected = int(bool((a["flags"] ^ b["flags"]) & TIP))
            if a["tip_diff"] or b["tip_diff"] != expected:
                raise ValueError("missing or false cross-pass difference")
            if any(r["kind"] == "Display" and r["flags"] & TIP for r in (a, b)):
                raise ValueError("display-only observation marked as TIP output")
            differences += expected
    return {
        "coded": len(coded),
        "quantized": len(qp),
        "qmin": min(qp),
        "qmax": max(qp),
        "q1_count": qp.count(1),
        "tip_count": len(tips),
        "tip_positions": sorted(tips),
        "probe_count": probe_tips,
        "tip_diff": differences,
    }


def audit(arm, root, inspector, sha):
    meta = json.loads((root / "scored.json").read_text())
    stream = root / "out.ivf"
    if (sha, digest(stream)) != (meta["scorer_sha256"], meta["ivf_sha256"]):
        raise ValueError("stale receipt")
    first, last = load(root)
    if len(last) > 512:
        raise ValueError("short development diagnostics only")
    headers = subprocess.run(
        [inspector, "inspect", "--json", str(stream)], check=True, capture_output=True, timeout=60
    )
    data = join(json.loads(headers.stdout), first, last)
    if any(data[k] != meta[k] for k in ("coded", "quantized", "qmin", "qmax", "q1_count")):
        raise ValueError(f"header count differs for {root}")
    setting = meta["experiment"].get("SPLOT_RND_BOUND")
    depth = meta["depth"]
    if setting:
        if setting == "probe":
            qs = {r["q"] for r in first if r["kind"] != "Display"}
            if len(qs) != 1:
                raise ValueError("the probe did not hold one step")
            expected = qs.pop()
        else:
            expected = {"best": 1, "worst": 255 + 24 * (depth - 8)}[setting]
        if any(r["q"] != expected for r in last if r["kind"] != "Display"):
            raise ValueError("endpoint was not fixed")
    return dict(arm=arm, id=root.name, ivf_sha256=meta["ivf_sha256"], fixed=setting, **data)


def collect(roots, inspector):
    inspector = tool(inspector)
    sha = digest(inspector)
    results, seen = [], set()
    for arg in roots:
        arm, dir_name = arg.split("=", 1)
        files = sorted(Path(dir_name).glob("*/scored.json"))
        if not files:
            raise ValueError(f"empty run {arm}")
        for path in files:
            row = audit(arm, path.parent, inspector, sha)
            key = arm, path.parent.name
            if key in seen:
                raise ValueError(f"duplicate row {key}")
            seen.add(key)
            results.append(row)
    return results


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    cli.add_argument("roots", nargs="+", help="arm=directory")
    cli.add_argument("--inspector", default="splot-stock")
    args = cli.parse_args()
    rows = collect(args.roots, args.inspector)
    save(args.out, rows, list(rows[0]))
    print(len(rows), "streams", sum(r["coded"] for r in rows), "coded")
    print("TIP outputs", Counter(r["arm"] for r in rows for _ in range(r["tip_count"])))
