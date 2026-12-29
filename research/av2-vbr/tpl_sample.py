# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Exercise forced keys under a single TPL intervention. Read one superblock per picture."""

import argparse
import csv
import json
import os
import subprocess
from collections import Counter
from fractions import Fraction
from pathlib import Path

import campaign
import pilot
from measure import digest, ivf, verify_input
from tables import POINTS, save

POLICIES = ("stock", "neutral", "half", "noise")
SOURCES = (
    "flash-cut-8b-30000-1001-96f",
    "dark-grain-10b-30-1-96f",
    "still-scroll-8b-30-1-96f",
    "fade-10b-30-1-96f",
    "thin-text-10b-60000-1001-96f",
    "mixed-ui-8b-30000-1001-96f",
)
FIELDS = [
    "policy",
    "prediction",
    "aq",
    "force",
    "trace",
    "exe_sha256",
    "weights_sha256",
    "decisions_sha256",
    "retries",
    "rejected_bits",
    "display_bits",
    "sampled",
    "offsets",
    "intra_only",
    "tip",
]
RECORD = [
    "id",
    "display",
    "order",
    "priced_intra",
    "signaled",
    "layer",
    "attempt",
    "committed",
    "packet",
    "bits",
    "offset",
    "q",
    "sb_q",
    "lambda_q16",
]


def numeric(path):
    with path.open() as f:
        return [{key: int(v) if v else None for key, v in row.items()} for row in csv.DictReader(f)]


def headers(path, row):
    parser = campaign.tool(pilot.TOOLS["splot"])
    if digest(parser) != row["scorer_sha256"] or row["frames"] > 512:
        raise ValueError("unexpected inspector or sample size")
    output = subprocess.run(
        [parser, "inspect", "--json", str(path)], check=True, capture_output=True, timeout=60
    )
    return [
        h for h in json.loads(output.stdout) if h.get("frame_header_core", {}).get("frame_type")
    ]


def inspect(row, decisions, packets, coded_headers):
    committed = {}
    seen = Counter()
    coded = Counter()
    rejected = 0
    for d in decisions:
        i = d["display"]
        if (
            i in committed
            or not 0 <= i < row["frames"]
            or d["attempt"] != seen[i]
            or d["committed"] not in (0, 1)
            or d["order"] != len(committed)
            or d["key"] not in (0, 1)
            or d["bits"] <= 0
            or d["bits"] % 8
        ):
            raise ValueError("unmatched or unordered attempt")
        seen[i] += 1
        if d["sb_q"] is not None:
            if not d["lambda_q16"] or d["lambda_q16"] < 0:
                raise ValueError("invalid measured lambda")
        elif d["lambda_q16"] is not None:
            raise ValueError("lambda without sampled block")
        if d["committed"]:
            if d["packet"] is None or not 0 <= d["packet"] < len(packets):
                raise ValueError("bad packet identity")
            committed[i] = d
            coded[d["packet"]] += d["bits"]
        else:
            if d["packet"] is not None:
                raise ValueError("rejected attempt billed")
            rejected += d["bits"]
    keys, intra_only, tips = [], [], []
    for (i, d), h in zip(committed.items(), coded_headers, strict=True):
        c = h["frame_header_core"]
        kind = c["frame_type"]
        if (
            d["packet"] != h["ivf_frame"]["index"]
            or kind not in ("key", "intra_only", "inter")
            or bool(d["key"]) != (kind != "inter")
        ):
            raise ValueError("coded type or packet mismatch")
        if kind == "key":
            keys.append(i)
        if kind == "intra_only":
            intra_only.append(i)
        tip = c.get("inter", {}).get("tip_frame_mode") == "as_output"
        q = c.get("quantization", {}).get("base_q_idx")
        if tip:
            if q is not None or kind != "inter":
                raise ValueError("invalid TIP signaling")
            tips.append(i)
        elif q != d["q"]:
            raise ValueError("signaled qindex differs from decision")
        d["signaled"] = "tip" if tip else kind
    if any(d["key"] != committed[d["display"]]["key"] for d in decisions):
        raise ValueError("attempt changed intra class")
    if (
        len(committed) != row["coded"]
        or sorted(keys) != row["keys"]
        or row["force"] not in keys
        or len(packets) != row["frames"]
        or sum(packets) != row["payload_bits"]
    ):
        raise ValueError("trace disagrees with bitstream")
    if row["policy"] == "neutral" and any(d["offset"] for d in decisions if not d["key"]):
        raise ValueError("nonzero neutral inter adjustment")
    difference = [bits - coded[i] for i, bits in enumerate(packets)]
    if min(difference) < 0 or sum(x > 0 for x in difference) != row["show_existing"]:
        raise ValueError("unexpected display-only payload")
    return {
        "retries": len(decisions) - len(committed),
        "rejected_bits": rejected,
        "display_bits": sum(difference),
        "sampled": sum(d["sb_q"] is not None for d in committed.values()),
        "offsets": sorted({d["offset"] for d in committed.values() if not d["key"]}),
        "intra_only": sorted(intra_only),
        "tip": sorted(tips),
    }


def measure(root, driver, folder, pattern, policy, structure, aq, threads, trace):
    name = pattern["name"]
    source = (folder / (name + ".y4m")).resolve()
    verify_input(source, pattern["input_sha256"])
    point = f"{name}-{structure}-aq{aq}-{policy}-t{threads}-{trace}"
    dest = root / point
    row = dict(
        pattern,
        id=point,
        source=str(source),
        engine="splot",
        preset=8,
        target_kbps=96,
        keyint=120,
        passes=2,
        policy=policy,
        prediction=structure,
        aq=aq,
        threads=threads,
        force=33,
        trace=trace,
        exe_sha256=digest(driver),
    )
    args = [driver, source, row["frames"], 96, 8, aq, structure, 33, threads, trace]
    cmd = list(map(str, args))
    path = dest / "scored.json"
    if not dest.exists():
        dest.mkdir()
        campaign.write_json(dest / "requested.json", row)
        os.environ["SPLOT_RND_TPL"] = policy
        try:
            campaign.run(cmd, dest, "encode", 600)
        finally:
            os.environ.pop("SPLOT_RND_TPL")
        row.update(campaign.score(dest, source, row, pilot.TOOLS))
        row.update(weights_sha256=digest(dest / "weights.csv"))
        if trace == "on":
            row.update(decisions_sha256=digest(dest / "decisions.csv"))
        campaign.write_json(path, row)
    else:
        saved = json.loads(path.read_text())
        if any(saved[k] != v for k, v in row.items()):
            raise ValueError("stale policy, driver or input")
        row = saved
    process = json.loads((dest / "encode.json").read_text())
    if process["argv"] != cmd or process["exit"] != 0:
        raise ValueError("inconsistent diagnostic command")
    for filename, tag in [
        ("out.ivf", "ivf"),
        ("weights.csv", "weights"),
        *([("decisions.csv", "decisions")] if trace == "on" else []),
    ]:
        verify_input(dest / filename, row[tag + "_sha256"])
    probe = numeric(dest / "weights.csv")
    if [d["display"] for d in probe] != list(range(row["frames"])):
        raise ValueError("missing probe index")
    packets, pts = ivf(
        dest / "out.ivf", row["frames"], Fraction(row["fps"]), (row["width"], row["height"])
    )
    if json.loads((dest / "packets.json").read_text()) != {"bits": packets, "pts": pts}:
        raise ValueError("unverified packet ledger")
    if packets != [d["bytes"] * 8 for d in numeric(dest / "reference.csv")]:
        raise ValueError("AVM packet mismatch")
    decisions = numeric(dest / "decisions.csv") if trace == "on" else []
    if row["force"] not in row["keys"]:
        raise ValueError("missing forced key")
    if trace == "on":
        ordered = headers(dest / "out.ivf", row)
        row.update(inspect(row, decisions, packets, ordered))
        for d in decisions:
            d["priced_intra"] = d.pop("key")
    return row, [dict(d, id=point) for d in decisions]


def run(args):
    if any(k.startswith("SPLOT_RND_") or k == "SPLOT_OBSERVE" for k in os.environ):
        raise ValueError("unexpected experimental environment")
    patterns = {p["name"]: p for p in json.loads((args.patterns / "patterns.json").read_text())}
    driver = campaign.tool(args.driver)
    args.root.mkdir(parents=True, exist_ok=True)
    data, samples, streams, probes = [], [], {}, {}
    sources = SOURCES[:1] if args.smoke else SOURCES
    for name in sources:
        pattern = patterns[name]
        if pattern["split"] not in ("cal", "dev"):
            raise ValueError("development patterns only")
        modes = ("ra", "ld") if name in SOURCES[:2] else ("ra",)
        for structure in modes:
            for aq in (50, 0):
                for policy in POLICIES:
                    trials = [(1, "on")]
                    if name == sources[0] and aq == 50 and policy in ("stock", "neutral"):
                        trials += [(4, "on"), (1, "off")]
                    for threads, trace in trials:
                        row, sample = measure(
                            args.root,
                            driver,
                            args.patterns,
                            pattern,
                            policy,
                            structure,
                            aq,
                            threads,
                            trace,
                        )
                        key = name, structure, aq
                        probe = row["weights_sha256"]
                        if probes.setdefault(key, probe) != probe:
                            raise ValueError("a final-pass policy changed the analysis")
                        video = row["ivf_sha256"], row["raw_sha256"]
                        if streams.setdefault((*key, policy), video) != video:
                            raise ValueError("tracing or worker count changed the stream")
                        data.append(row)
                        samples.extend(sample)
                        print(
                            row["id"],
                            row["actual_kbps"],
                            row.get("sampled"),
                            row["keys"],
                            flush=True,
                        )
                        save(args.root.with_suffix(".points.csv"), data, POINTS + FIELDS)
                        save(args.root.with_suffix(".decisions.csv"), samples, RECORD)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("--patterns", type=Path, default=Path("/workspace/inputs/patterns"))
    cli.add_argument("--driver", default="tpl-sample")
    cli.add_argument("--smoke", action="store_true")
    run(cli.parse_args())
