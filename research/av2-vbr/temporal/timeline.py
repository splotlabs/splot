# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Read existing Splot experiment receipts and recover display-order and packet-order observations."""

import itertools
import json
import math
import sys
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path
from statistics import fmean

# The research branch keeps the benchmark helpers directly above temporal/.
parent = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(parent if (parent / "campaign.py").is_file() else parent / "bench"))

from campaign import check_passes, read_pass_logs
from measure import digest, ivf, rate_metrics, read_csv, temporal
from traces import load


@dataclass
class Point:
    meta: dict
    windows: list
    retries: list | None
    samples: list
    cumulative: list | None


def read(path):
    return json.loads(path.read_text())


def rates_and_windows(meta, samples, bits, pts, retries=None):
    """Retain missing windows without computing quantiles on the surviving subset."""
    frames, fps, rate = meta["frames"], Fraction(meta["fps"]), meta["target_kbps"]
    if len(samples) != frames or len(bits) != len(pts) or any(b <= 0 for b in bits):
        raise ValueError("invalid timeline")
    if retries is not None and (len(retries) != frames or min(retries) < 0):
        raise ValueError("invalid attempt counts")
    actual = rate_metrics(bits, fps, rate, frames)
    for name in ("payload_bits", "packets", "actual_kbps", "peak_bits", "p95_bits"):
        if name in meta and actual[name] != meta[name]:
            raise ValueError(f"{meta['id']} inconsistent {name}")
    n = min(frames, math.ceil(fps))
    total = missing = 0
    windows = []
    for i, current in enumerate(samples):
        if i >= n:
            old = samples[i - n]
            if math.isfinite(old):
                total -= old
            else:
                missing -= 1
        if math.isfinite(current):
            total += current
        else:
            missing += 1
        if i + 1 >= n:
            windows.append(total / n if not missing else None)
    quality = temporal(samples, fps)
    for k in ("worst_s_y", "last_s_y", "p95_jump_y"):
        if k in meta and (k not in quality or not math.isclose(meta[k], quality[k], abs_tol=1e-8)):
            raise ValueError(f"{meta['id']} inconsistent {k}")
    metrics = {
        "window_frames": n,
        "windows": len(windows),
        "finite_windows": sum(x is not None for x in windows),
        "nonfinite_frames": sum(not math.isfinite(q) for q in samples),
        "recodes": sum(retries) if retries is not None else None,
        "max_recodes": max(retries) if retries is not None else None,
    }
    # Keep the rational title budget throughout. A packet can include hidden frames.
    budget = Fraction(1000 * frames * rate, 1) / fps
    charged = list(itertools.accumulate(bits, initial=0))
    metrics.update(
        target_bits=str(budget),
        error_bits=float(charged[-1] - budget),
        first_over_packet_count=next((i for i, b in enumerate(charged) if b > budget), None),
        peak_packet_index=bits.index(max(bits)),
    )
    sequential = len(bits) == frames and all(i == t for i, t in enumerate(pts))
    if sequential:
        early = range(1, frames + 1)
        debt = [charged[i] * budget.denominator * frames - budget.numerator * i for i in early]
        most = max(debt)
        metrics.update(
            frontload_pct=max(0, most) * 100 / (frames * budget.numerator),
            frontload_frames=debt.index(most) + 1 if most > 0 else None,
            last_window_bits=charged[-1] - charged[-n - 1],
            **{f"budget{n}": pct for n, pct in actual["budget_pct"].items()},
        )
    for key in ("worst_s_y", "last_s_y", "p95_jump_y", "std_y", "temporal_exclusion"):
        if key in meta and key not in quality:
            raise ValueError(f"{meta['id']} inconsistent {key}")
    # Separate the last second around a key occurring inside that window.
    metrics.update(first_s_y=windows[0])
    if meta.get("keys") and meta["keys"][-1] >= frames - n:
        key = meta["keys"][-1]
        for label, start, stop in (
            ("pre_key", frames - n, key),
            ("key", key, key + 1),
            ("post_key", key + 1, frames),
        ):
            part = samples[start:stop]
            if part:
                if all(map(math.isfinite, part)):
                    metrics[label + "_y"] = fmean(part)
                if sequential:
                    metrics[label + "_bits"] = charged[stop] - charged[start]
    return Point(
        dict(meta, **actual, **quality, **metrics),
        windows,
        retries,
        samples,
        charged if sequential else None,
    )


def read_stream(meta, path):
    checked = meta["engine"] == "splot"
    if digest(path) != meta["ivf_sha256"]:
        raise ValueError(f"{meta['id']} stale IVF")
    frames = meta["frames"]
    if meta["immediate"] + meta["implicit"] != frames:
        raise ValueError(f"{meta['id']} incomplete displays")
    if (
        sorted(set(meta["keys"])) != meta["keys"]
        or meta["keys"][:1] != [0]
        or meta["keys"][-1] >= frames
    ):
        raise ValueError(f"{meta['id']} bad key list")
    return ivf(
        path,
        frames,
        Fraction(meta["fps"]),
        (meta["width"], meta["height"]),
        sequential=checked,
        implicit=not checked,
    )


def ordered(rows, n, field):
    pts = [int(x[field]) for x in rows]
    if sorted(pts) != list(range(n)) or (field == "index" and pts != sorted(pts)):
        raise ValueError("incomplete or ambiguous display order")
    return [float(r["xpsnr_y"]) for r in sorted(rows, key=lambda x: int(x[field]))]


def audit_point(meta, folder, receipt):
    movie = folder / (meta["id"] + ".ivf")
    if receipt["ivf_sha256"] != meta["ivf_sha256"] or int(receipt["frames"]) != meta["frames"]:
        raise ValueError("unmatched legacy decode")
    meta.update(
        raw_sha256=receipt["raw_sha256"], pass_evidence="manifest", quality_source="pts-4dp"
    )
    bits, pts = read_stream(meta, movie)
    scores = read_csv(movie.with_suffix(".csv"))
    if sum(int(r["bits"]) for r in scores) != meta["stats_bits"]:
        raise ValueError("unmatched legacy frame CSV")
    samples = ordered(scores, meta["frames"], "pts")
    # The archived CLI supplies frame XPSNR rounded to 4 digits, in coding order.
    # Check its root-error mean against the decoded video measurement.
    mean = fmean(10 ** (-x / 20) for x in samples)
    if mean and not math.isclose(-20 * math.log10(mean), meta["xpsnr_y"], abs_tol=0.000051):
        raise ValueError("unmatched legacy video score")
    return rates_and_windows(meta, samples, bits, pts)


def campaign_point(meta, folder):
    name = meta["id"]
    bits, pts = read_stream(meta, folder / "out.ivf")
    if read(folder / "packets.json") != {"bits": bits, "pts": pts}:
        raise ValueError(f"{name} packet record mismatch")
    encoded = read(folder / "encoded.json")
    for k in (
        "engine",
        "preset",
        "input_sha256",
        "ivf_sha256",
        "exe_sha256",
        "frames",
        "target_kbps",
        "passes",
        "threads",
        "keyint",
        "processes",
        "trace",
        "extra",
        "experiment",
        "fixed_keys",
    ):
        if meta.get(k) != encoded.get(k):
            raise ValueError(f"{name} stale campaign metadata {k}")
    procs = meta["processes"]
    if not procs or any(
        p["exit"] != 0 or read(folder / f"encode{i}.json") != p for i, p in enumerate(procs, 1)
    ):
        raise ValueError(f"{name} encoder failure")
    for key in ("scores", "decode", "reference", "validate", "inspect"):
        if read(folder / f"{key}.json")["exit"] != 0:
            raise ValueError(f"{name} missing verification")
    engine = meta["engine"]
    if engine == "splot" and (
        len(procs) != 1 or ("--two-pass" in procs[0]["argv"]) != (meta["passes"] == 2)
    ):
        raise ValueError("incorrect Splot pass selection")
    stats = folder / "pass.log"
    size = stats.stat().st_size if stats.exists() else 0
    if size != meta["analysis_bytes"] or (size and digest(stats) != meta["stats_sha256"]):
        raise ValueError(f"{name} stale analysis log")
    logs = read_pass_logs(folder, engine, len(procs))
    check_passes(engine, meta["passes"], logs, size, meta.get("audit", False))
    meta.update(
        pass_evidence="logs" if meta.get("audit") or engine != "splot" else "command",
        quality_source="decoded",
    )
    rows = read_csv(folder / "scores.stdout")
    if (
        not rows
        or rows[-1]["kind"] != "video"
        or int(rows[-1]["index"]) != meta["frames"]
        or any(x["kind"] != "frame" for x in rows[:-1])
    ):
        raise ValueError(f"{name} incomplete scores")
    y = float(rows[-1]["xpsnr_y"])
    if (y if math.isfinite(y) else None) != meta["xpsnr_y"]:
        raise ValueError(f"{name} stale scores")
    samples = ordered(rows[:-1], meta["frames"], "index")
    retries = None
    if meta.get("trace"):
        first, last = load(folder)

        def keyframes(part):
            return [r["display"] for r in part if r["kind"] == "Key"]

        if meta["passes"] != 2 or keyframes(last) != meta["keys"]:
            raise ValueError("inconsistent trace keys or pass count")
        retries = [max(0, r["attempts"] - 1) for r in last]
        meta.update(
            pass_evidence="trace",
            probe_keys=keyframes(first),
            last_key_q=last[meta["keys"][-1]]["q"],
            last_key_grant=last[meta["keys"][-1]]["grant"],
            probe_recodes=sum(max(0, r["attempts"] - 1) for r in first),
        )
    return rates_and_windows(meta, samples, bits, pts, retries)


def records(path):
    """Yield lightweight metadata and a deferred loader for one legacy audit or campaign."""
    archive = path / "payload.json"
    if archive.is_file():
        checked = read_csv(path.parent / "verified.csv")
        receipts = {r["id"]: r for r in checked}
        if len(receipts) != len(checked):
            raise ValueError("duplicate legacy decode")
        for r in read(archive):
            name = r["id"]
            if Path(name).name != name:
                raise ValueError("invalid legacy identifier")
            r.update(
                engine="splot",
                threads=1,
                split="dev",
                title_id="moving" if r["source"] == "hold" else r["source"],
            )
            for k in ("passes", "preset", "target_kbps"):
                r[k] = int(r[k])
            films = list((path.parent / "stock").glob("*/" + name + ".ivf"))
            if len(films) != 1:
                raise ValueError(f"{name} missing or ambiguous legacy stream")
            folder = films[0].parent
            yield r, (audit_point, folder, receipts[name])
    else:
        for folder in sorted(path.iterdir()):
            file = folder / "scored.json"
            if not file.is_file():
                file = folder / "requested.json"
                if not file.is_file():
                    continue
            r = read(file)
            if r.setdefault("id", folder.name) != folder.name:
                raise ValueError("mismatched campaign id")
            r.setdefault("content", "auto")
            r["source"] = Path(r["source"]).stem
            yield r, (campaign_point, folder) if file.name == "scored.json" else None
