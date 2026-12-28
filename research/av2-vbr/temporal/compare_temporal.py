# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Compare verified temporal receipts at measured and bracketed payloads. Never encode or score."""

import argparse
import collections
import itertools
import json
import math
from bisect import bisect_left
from fractions import Fraction
from pathlib import Path

# Load the shared benchmark tools through timeline's layout detection.
from timeline import Point, records

# isort: split

from measure import bd, percent_order, split_check
from tables import save

IDENTITY = [
    "title_id",
    "source",
    "split",
    "input_sha256",
    "width",
    "height",
    "depth",
    "chroma",
    "full_range",
    "frames",
    "fps",
    "keyint",
    "keys",
    "threads",
    "content",
    "scorer_sha256",
]
GUARDS = ("worst_s_y", "last_s_y", "p95_jump_y", "p95_bits", "peak_bits")


def conflicts(left, right, allow_extra=False):
    bad = [k for k in IDENTITY if k not in left or left[k] != right.get(k)]
    for k in ("frame_score_sha256", "avmdec_sha256"):
        if k in left and k in right and left[k] != right[k]:
            bad.append(k)
    if not allow_extra and left.get("extra", []) != right.get("extra", []):
        bad.append("extra")
    if left.get("fixed_keys", False) != right.get("fixed_keys", False):
        bad.append("fixed_keys")
    if (
        left.get("ivf_sha256")
        and left["ivf_sha256"] == right["ivf_sha256"]
        and left["raw_sha256"] != right["raw_sha256"]
    ):
        bad.append("decode_mismatch")
    return bad


def mix(a, b, t):
    return None if a is None or b is None else a + (b - a) * t


def bracket(points, bits):
    """Piecewise linear in log delivered bits. Interpolate window means and scalar summaries separately."""
    sizes = [p.meta["payload_bits"] for p in points]
    j = bisect_left(sizes, bits)
    if j < len(points) and sizes[j] == bits:
        return points[j]
    if j == 0 or j >= len(points):
        raise ValueError("outside common payload interval")
    a, b = points[j - 1 : j + 1]
    lo, hi = sizes[j - 1 : j + 1]
    t = math.log(bits / lo) / math.log(hi / lo)
    row = {k: mix(a.meta.get(k), b.meta.get(k), t) for k in GUARDS}
    row.update(
        id=f"{a.meta['id']}..{b.meta['id']}",
        payload_bits=bits,
        actual_kbps=float(Fraction(a.meta["fps"]) * bits / (1000 * a.meta["frames"])),
        window_frames=a.meta["window_frames"],
    )
    windows = [mix(x, y, t) for x, y in zip(a.windows, b.windows, strict=True)]
    return Point(row, windows, None, [], None)


def shared_knots(left, right):
    if min(len(left), len(right)) < 4:
        raise ValueError("fewer than four paired targets")
    for points in (left, right):
        sizes = [p.meta["payload_bits"] for p in points]
        if any(b <= a for a, b in itertools.pairwise(sizes)):
            raise ValueError("duplicate or nonmonotone payload")
        if any(p.meta["keys"] != points[0].meta["keys"] for p in points):
            raise ValueError("key locations change across bracket")
    lo = max(points[0].meta["payload_bits"] for points in (left, right))
    hi = min(points[-1].meta["payload_bits"] for points in (left, right))
    if hi <= lo:
        raise ValueError("no common payload interval")
    return sorted(
        {p.meta["payload_bits"] for p in left + right if lo <= p.meta["payload_bits"] <= hi}
    )


def match(abits, bbits, near_pct):
    if abits == bbits:
        return "exact"
    if 100 * abs(bbits - abits) <= near_pct * abits:
        return "near"
    return "different"


def compare(a, b, mode):
    """The thresholds diagnose measurements. Near matches and estimates carry no pass verdict."""
    left, right = a.meta, b.meta
    n = left["window_frames"]
    row = {"mode": mode}
    for side, meta in (("a", left), ("b", right)):
        for field in (
            "id",
            "target_kbps",
            "actual_kbps",
            "payload_bits",
            "worst_at",
            "recodes",
            "max_recodes",
        ):
            row[f"{side}_{field}"] = meta.get(field)
    row["rate_gap_pct"] = (
        100 * (right["payload_bits"] - left["payload_bits"]) / left["payload_bits"]
    )
    if mode == "different":
        return row
    if (
        left.get("ivf_sha256")
        and left["ivf_sha256"] == right.get("ivf_sha256")
        and any(
            not math.isclose(x, y, abs_tol=0.000051)
            for x, y in zip(a.samples, b.samples, strict=True)
        )
    ):
        raise ValueError("same stream with different display scores")
    row.update(window_frames=n, windows=len(a.windows))
    valid = [
        (i, y - x)
        for i, (x, y) in enumerate(zip(a.windows, b.windows, strict=True))
        if x is not None and y is not None
    ]
    row["finite_windows"] = len(valid)
    row["loss_windows"] = sum(d < -0.5 - 1e-10 for _, d in valid)
    flags = []
    if len(valid) == len(a.windows):
        i, delta = min(valid, key=lambda x: x[1])
        row.update(
            min_window_at=i,
            min_window_delta_y=delta,
            p95_abs_window_delta_y=percent_order([abs(x) for _, x in valid], 0.95),
            min_of_windows_delta_y=min(b.windows) - min(a.windows),
        )
        if a.samples and b.samples:
            changes = [
                abs(y1 - y0) - abs(x1 - x0)
                for (x0, x1), (y0, y1) in zip(
                    itertools.pairwise(a.samples), itertools.pairwise(b.samples), strict=True
                )
            ]
            row["paired_p95_jump_delta_y"] = percent_order(changes, 0.95) if changes else 0
            row["p95_abs_frame_delta_y"] = percent_order(
                [abs(x - y) for x, y in zip(a.samples, b.samples, strict=True)], 0.95
            )
    else:
        flags.append("incomplete_windows")
    for metric in GUARDS:
        x, y = left.get(metric), right.get(metric)
        if x is None or y is None:
            continue
        if metric.endswith("_bits"):
            row[f"ratio_{metric}"] = y / x
            if y > 1.2 * x + 1e-8:
                flags.append(metric)
        else:
            row[f"delta_{metric}"] = y - x
            if (y - x if metric == "p95_jump_y" else x - y) > 0.5 + 1e-10:
                flags.append(metric)
    if (
        "delta_worst_s_y" in row
        and "min_of_windows_delta_y" in row
        and (row["delta_worst_s_y"] < -0.5 - 1e-10)
        != (row["min_of_windows_delta_y"] < -0.5 - 1e-10)
    ):
        flags.append("window_order_conflict")
    if b.retries is not None and max(b.retries) > 3:
        flags.append("frame_recodes")
    if a.retries is not None and b.retries is not None:
        row["recodes_delta"] = sum(b.retries) - sum(a.retries)
        row["max_frame_recodes_delta"] = max(
            y - x for x, y in zip(a.retries, b.retries, strict=True)
        )
        if row["recodes_delta"] > 0:
            flags.append("more_recodes")
    row["signals"] = " ".join(flags)
    return row


def window_rows(row, a, b):
    common = {k: row[k] for k in ("mode", "a_id", "b_id", "a_payload_bits", "b_payload_bits")}
    for start, (x, y) in enumerate(zip(a.windows, b.windows, strict=True)):
        end = start + row["window_frames"]
        entry = dict(common, start=start, end=end, a_y=x, b_y=y)
        if x is not None and y is not None:
            entry["delta_y"] = y - x
        for label, p in (("a", a), ("b", b)):
            if p.cumulative is not None:
                entry[label + "_bits"] = p.cumulative[end] - p.cumulative[start]
        yield entry


def comparisons(one, two, expected, near_pct, allow_extra, summary):
    """Pair nominal rates first. All rows on a mismatched ladder remain visible."""
    mismatch = False
    for target in sorted(expected):
        a, b = one.get(target), two.get(target)
        missing = ["missing_" + key for key, point in (("a", a), ("b", b)) if not point]
        invalid = missing or conflicts(a.meta, b.meta, allow_extra)
        if invalid:
            mismatch = True
            yield (
                {
                    "mode": "invalid",
                    "target": target,
                    "signals": " ".join(invalid),
                    "a_id": a.meta["id"] if a else None,
                    "b_id": b.meta["id"] if b else None,
                },
                None,
                None,
            )
            continue
        mode = match(a.meta["payload_bits"], b.meta["payload_bits"], near_pct)
        yield dict(compare(a, b, mode), target=target), a, b
    for (ta, a), (tb, b) in itertools.product(sorted(one.items()), sorted(two.items())):
        if ta == tb or conflicts(a.meta, b.meta, allow_extra):
            continue
        kind = match(a.meta["payload_bits"], b.meta["payload_bits"], near_pct)
        if kind != "different":
            yield compare(a, b, "cross-" + kind), a, b
    if mismatch:
        summary["invalid"] = "unmatched settings or targets"
        return
    arms = [[arm[t] for t in sorted(expected)] for arm in (one, two)]
    try:
        knots = shared_knots(*arms)
    except ValueError as exc:
        summary["invalid"] = str(exc)
        return
    summary.update(common_lo_bits=knots[0], common_hi_bits=knots[-1], knots=len(knots))
    try:
        if any(p.meta.get("saturated") for points in arms for p in points):
            raise ValueError("saturated score")
        summary["quality_coverage"] = bd(*([p.meta for p in arm] for arm in arms))["coverage"]
    except (ValueError, TypeError) as exc:
        summary["invalid"] = str(exc)
        return
    for bits in knots:
        a, b = (bracket(arm, bits) for arm in arms)
        if not (a.samples and b.samples):
            yield compare(a, b, "interpolated"), a, b


LABEL = ["source", "content", "preset", "threads", "keyint"]
POINTS = [
    "side",
    "id",
    "title_id",
    "source",
    "content",
    "split",
    "engine",
    "preset",
    "passes",
    "threads",
    "keyint",
    "target_kbps",
    "width",
    "height",
    "depth",
    "chroma",
    "full_range",
    "frames",
    "fps",
    "keys",
    "probe_keys",
    "pass_evidence",
    "quality_source",
    "payload_bits",
    "packets",
    "target_bits",
    "error_bits",
    "actual_kbps",
    "error_pct",
    "abs_error_pct",
    "first_over_packet_count",
    "frontload_pct",
    "frontload_frames",
    "budget9",
    "budget22",
    "budget24",
    "budget48",
    "budget72",
    "budget96",
    "first_s_y",
    "last_window_bits",
    "pre_key_y",
    "pre_key_bits",
    "key_y",
    "key_bits",
    "post_key_y",
    "post_key_bits",
    "last_key_q",
    "last_key_grant",
    "peak_bits",
    "peak_packet_index",
    "p95_bits",
    "non_immediate",
    "show_existing",
    "implicit",
    "qmin",
    "qmax",
    "q1_count",
    "window_frames",
    "windows",
    "finite_windows",
    "nonfinite_frames",
    "xpsnr_y",
    "worst_s_y",
    "worst_at",
    "last_s_y",
    "p95_jump_y",
    "std_y",
    "recodes",
    "max_recodes",
    "probe_recodes",
    "temporal_exclusion",
    "saturated",
    "settings",
    "input_sha256",
    "ivf_sha256",
    "raw_sha256",
    "exe_sha256",
    "scorer_sha256",
    "avmdec_sha256",
    "frame_score_sha256",
]
PAIR = LABEL + [
    "mode",
    "target",
    "a_id",
    "b_id",
    "a_target_kbps",
    "b_target_kbps",
    "a_actual_kbps",
    "b_actual_kbps",
    "a_payload_bits",
    "b_payload_bits",
    "rate_gap_pct",
    "window_frames",
    "windows",
    "finite_windows",
    "a_worst_at",
    "b_worst_at",
    "delta_worst_s_y",
    "delta_last_s_y",
    "delta_p95_jump_y",
    "paired_p95_jump_delta_y",
    "p95_abs_frame_delta_y",
    "loss_windows",
    "min_window_at",
    "min_window_delta_y",
    "min_of_windows_delta_y",
    "p95_abs_window_delta_y",
    "ratio_p95_bits",
    "ratio_peak_bits",
    "a_recodes",
    "b_recodes",
    "a_max_recodes",
    "b_max_recodes",
    "recodes_delta",
    "max_frame_recodes_delta",
    "signals",
]
WINDOW = [
    "mode",
    "a_id",
    "b_id",
    "a_payload_bits",
    "b_payload_bits",
    "start",
    "end",
    "a_y",
    "b_y",
    "delta_y",
    "a_bits",
    "b_bits",
]
LADDER = LABEL + [
    "targets",
    "anchor",
    "test",
    "exact",
    "near",
    "different",
    "invalid_pairs",
    "interpolated",
    "cross_exact",
    "cross_near",
    "exact_complete",
    "near_complete",
    "estimated_complete",
    "exact_signals",
    "near_signals",
    "estimated_signals",
    "recodes_known",
    *(
        f"{tag}_{key}"
        for tag in ("exact", "near", "estimated")
        for key in ("windows", "finite_windows", "loss_windows")
    ),
    "common_lo_bits",
    "common_hi_bits",
    "knots",
    "quality_coverage",
    "full_exact_coverage",
    "invalid",
]


def settings(row):
    return json.dumps(
        [
            row.get("experiment", {}),
            row.get("extra", []),
            row.get("fixed_keys", False),
            row.get("analysis_preset"),
            row.get("lp"),
            row.get("tune"),
        ],
        separators=(",", ":"),
        sort_keys=True,
    )


def select(args, side):
    engine, passes, preset = [getattr(args, f"{side}_{k}") for k in ("engine", "passes", "preset")]
    groups = collections.defaultdict(dict)
    for r, loader in records(getattr(args, side)):
        if (
            r["engine"] != engine
            or r["passes"] != passes
            or (preset is not None and r["preset"] != preset)
        ):
            continue
        if args.sources and r["source"] not in args.sources:
            continue
        if any(
            (v := getattr(args, k)) is not None and r[k] != v
            for k in ("content", "keyint", "threads")
        ):
            continue
        rate = r["target_kbps"]
        if args.targets and rate not in args.targets:
            continue
        if loader is None:
            raise ValueError(f"{side}: pending result {r['id']}")
        r["settings"] = settings(r)
        group = {k: r[k] for k in LABEL}
        if preset is not None:
            group["preset"] = f"{args.anchor_preset}vs{args.test_preset}"
        bucket = groups[tuple(group.values())]
        if rate in bucket or rate <= 0:
            raise ValueError(f"{side}: duplicate or invalid target {rate}")
        if bucket:
            sample = next(iter(bucket.values()))[0]
            if any(
                r.get(k) != sample.get(k)
                for k in (
                    "input_sha256",
                    "exe_sha256",
                    "scorer_sha256",
                    "frame_score_sha256",
                    "avmdec_sha256",
                    "settings",
                    "host",
                    "frames",
                    "fps",
                    "depth",
                    "full_range",
                )
            ):
                raise ValueError(f"{side}: mixed configurations in {r['id']}")
        bucket[rate] = r, loader
    if not groups:
        raise ValueError(f"{side}: no selected receipts")
    return groups


def materialize(bucket, side, rows):
    points = {}
    for rate, (meta, (fn, *args)) in sorted(bucket.items()):
        p = fn(meta.copy(), *args)
        points[rate] = p
        rows.append(dict(p.meta, side=side))
    return points


def export(args):
    if (args.anchor_preset is None) != (args.test_preset is None):
        raise ValueError("specify both preset selections or neither")
    if args.near_pct < 0 or args.near_pct > 100:
        raise ValueError("invalid near tolerance")
    groups = [select(args, side) for side in ("anchor", "test")]
    identities = [r for arm in groups for bucket in arm.values() for r, _ in bucket.values()]
    split_check(identities)
    if args.sources and (absent := set(args.sources) - {r["source"] for r in identities}):
        raise ValueError(f"unobserved sources: {sorted(absent)}")
    dest = args.out
    dest.mkdir(parents=True, exist_ok=False)
    points, measured, estimated, ladders = [], [], [], []

    def windows():
        for key in sorted(groups[0].keys() | groups[1].keys()):
            label = dict(zip(LABEL, key, strict=True))
            a, b = (
                materialize(arm.get(key, {}), side, points)
                for side, arm in zip(("anchor", "test"), groups, strict=True)
            )
            expected = set(args.targets or a.keys() | b.keys())
            summary = dict(label, targets=sorted(expected), anchor=len(a), test=len(b))
            counts = collections.Counter()
            for row, pa, pb in comparisons(
                a, b, expected, args.near_pct, args.allow_extra_delta, summary
            ):
                mode = row["mode"]
                counts[mode.replace("-", "_") if mode != "invalid" else "invalid_pairs"] += 1
                modeled = mode == "interpolated"
                table = estimated if modeled else measured
                table.append(dict(label, **row))
                if mode in ("invalid", "different"):
                    continue
                tag = "estimated" if modeled else mode
                for field in ("windows", "finite_windows", "loss_windows"):
                    counts[tag + "_" + field] += row[field]
                if row["finite_windows"] == row["windows"]:
                    counts[tag + "_complete"] += 1
                if row["signals"]:
                    counts[tag + "_signals"] += 1
                if mode in ("exact", "near") and "recodes_delta" in row:
                    counts["recodes_known"] += 1
                yield from window_rows(row, pa, pb)
            summary["full_exact_coverage"] = "invalid" not in summary and counts[
                "exact_complete"
            ] == len(expected)
            for k in LADDER[LADDER.index("exact") : LADDER.index("common_lo_bits")]:
                summary[k] = counts[k]
            ladders.append(summary)

    save(dest / "windows.csv", windows(), WINDOW)
    for name, rows, columns in (
        ("points", points, POINTS),
        ("measured", measured, PAIR),
        ("common", estimated, PAIR),
        ("coverage", ladders, LADDER),
    ):
        save(dest / f"{name}.csv", rows, columns)
        print(name, len(rows))
    config = {
        k: str(v) if isinstance(v, Fraction) else v
        for k, v in vars(args).items()
        if not isinstance(v, Path)
    }
    config.update(schema=1, anchor=args.anchor.name, test=args.test.name)
    (dest / "selection.json").write_text(json.dumps(config, indent=2, sort_keys=True) + "\n")
    return ladders


def options(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    for key in ("out", "anchor", "test"):
        cli.add_argument(key, type=Path)
    for side in ("anchor", "test"):
        cli.add_argument(f"--{side}-engine", default="splot")
        cli.add_argument(f"--{side}-passes", type=int, choices=(1, 2), default=2)
        cli.add_argument(f"--{side}-preset", type=int)
    cli.add_argument("--threads", type=int)
    cli.add_argument("--keyint", type=int)
    cli.add_argument("--sources", nargs="+")
    cli.add_argument("--targets", nargs="+", type=int)
    cli.add_argument("--content", choices=("natural", "screen", "auto"))
    cli.add_argument("--near-pct", type=Fraction, default=Fraction(1))
    cli.add_argument(
        "--allow-extra-delta", action="store_true", help="compare an explicit CLI ablation"
    )
    args = cli.parse_args(argv)
    if args.targets and (len(args.targets) != len(set(args.targets)) or min(args.targets) <= 0):
        cli.error("targets must be unique and positive")
    return args


if __name__ == "__main__":
    export(options())
