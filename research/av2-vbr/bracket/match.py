# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Reduce the diagnostic ladder without interpolating time or declaring a winner."""

import re
from collections import defaultdict

import fronts
import native
import report as rd
from measure import check_pairs


def effective(job, log, payload):
    """Parse runtime evidence. Keep inferred Splot table limits distinct from measured values."""
    w, h, fps, depth, frames, rate, preset, k = (
        job[f]
        for f in ("width", "height", "fps", "depth", "frames", "target_kbps", "preset", "keyint")
    )
    if job["engine"] == "splot":
        expected = (
            f"{w}x{h} yuv420 {depth}-bit {int(fps)}.00 fps, vbr {rate} kbit/s, "
            f"preset {preset}, 1 threads"
        )
        if expected not in log or f"frame {frames}/{frames} " not in log:
            raise ValueError("unverified Splot effective settings or count")
        natural = 4 if preset <= 7 else 2 if preset < 10 else 1
        return {
            "evidence": "CLI summary and pinned stock preset table",
            "content": "auto",
            "xpsnr_aq": 50,
            "lookahead_table": 8,
            "bitrate_mini_gop_natural": natural,
            "bitrate_mini_gop_screen": 8 if preset <= 8 else natural,
            "effective_structure": None,
            "scene_cut": "auto",
            "threads": 1,
        }
    compact = [" ".join(line.split()) for line in log.splitlines()]
    if sum("SVT-AV2 Encoder Lib v0.1" in line for line in compact) != job["passes"]:
        raise ValueError("unexpected SVT version or pass count")

    def read(field):
        prefix = f"Svt[info]: SVT [config]: {field} : "
        values = [line.removeprefix(prefix) for line in compact if line.startswith(prefix)]
        if len(values) != 1:
            raise ValueError(f"missing or repeated SVT {field}")
        return values[0]

    for key, value in {
        "width / height / fps numerator / fps denominator": f"{w} / {h} / {fps} / 1",
        "bit-depth / color format": f"{depth} / YUV420",
        "preset / tune / pred struct": f"{preset} / PSNR / random access",
        "BRC mode / target bitrate (kbps)": f"VBR / {rate}",
        "AQ mode / Variance Boost": "2 / 0",
    }.items():
        if read(key) != value:
            raise ValueError(f"unexpected SVT {key}")
    gop = read("gop size / mini-gop size / key-frame type")
    match = re.fullmatch(rf"{k} / ([1-9][0-9]*) / key frame", gop)
    asm = re.findall(r"\[asm level selected\s*:\s*up to ([\w.-]+)\]", log)
    pp = re.findall(r"Number of PPCS (\d+)", log)
    summary = f"{frames} {int(fps)}.00 fps {payload // 8} "
    if (
        not match
        or len(asm) != 1
        or len(pp) != 1
        or compact.count("Svt[info]: Level of Parallelism: 1") != 1
        or sum(line.startswith(summary) for line in compact) != 1
    ):
        raise ValueError("unexpected SVT GOP, budget, assembly, count or bytes")
    warnings = [line for line in compact if line.startswith("Svt[warn]")]
    lookahead = re.findall(r"Force the look_ahead_distance to be (\d+)", log)
    return {
        "evidence": "SVT runtime summary",
        "random_access": True,
        "key_frame": True,
        "gop": k,
        "mini_gop": int(match[1]),
        "forced_lookahead": int(lookahead[0]) if lookahead else None,
        "warnings": warnings,
        "lp": 1,
        "ppcs": int(pp[0]),
        "asm": asm[0],
        "aq": 2,
        "tune": "PSNR",
    }


def compare(a, b):
    check_pairs([a], [b], native.KEYS + ("passes", "timing"))
    for point in (a, b):
        if point.get("saturated") or not all(
            fronts.positive(point[k])
            for k in (
                "actual_kbps",
                "wall_s",
                "cpu_s",
                "xpsnr_y",
                "xpsnr_611",
                "worst_s_y",
            )
        ):
            raise ValueError("invalid or saturated operating point")
    if a["keys"] != list(range(0, a["frames"], a["keyint"])):
        raise ValueError("observed keys differ from registered spacing")
    return {
        "ratios": {k: b[k] / a[k] for k in ("cpu_s", "wall_s", "actual_kbps", "peak_kib")},
        "inside_single_sample_5pct": rd.within_cost(a, b),
        "matched_time": False,
    }


def neighbors(rows):
    """Nearest measured Splot CPU samples on either side of one rival cost."""
    result = {}
    for key, group in sorted(rows.items()):
        below = [(1 - ratio, name) for name, ratio in group if ratio <= 1]
        above = [(ratio - 1, name) for name, ratio in group if ratio >= 1]
        result[key] = {
            "at_or_below": min(below)[1] if below else None,
            "at_or_above": min(above)[1] if above else None,
            "bracketed": bool(below and above),
        }
    return result


def report(plan, jobs, rows, failures):
    if set(rows) & set(failures) or set(rows) | set(failures) != set(jobs):
        raise ValueError("incomplete or conflicting point ledger")
    curves, candidates, groups = defaultdict(list), defaultdict(list), defaultdict(dict)
    points = []
    for left, right in plan["pairs"]:
        pair = {"names": [left, right]}
        points.append(pair)
        key = jobs[left]["setting"] + "--" + jobs[right]["setting"]
        curves[key].append(pair)
        if left in failures or right in failures:
            pair["blocked"] = "missing or failed point"
            continue
        a, b = rows[left], rows[right]
        try:
            pair.update(compare(a, b))
        except ValueError as error:
            pair["blocked"] = str(error)
            continue
        candidates[left].append((right, pair["ratios"]["cpu_s"]))
        for row in (a, b):
            cell = f"{row['title_id']}-{row['passes']}p-r{row['target_kbps']}"
            groups[cell][row["point"]] = row
    summary, speed = {}, defaultdict(list)
    for key, pairs in curves.items():
        valid = all("blocked" not in pair for pair in pairs)
        summary[key] = item = {
            "all_costs_inside_single_sample_5pct": valid
            and all(pair["inside_single_sample_5pct"] for pair in pairs),
        }
        if valid:
            deviation = max(
                abs(pair["ratios"][field] - 1) for pair in pairs for field in ("wall_s", "cpu_s")
            )
            left, right = pairs[0]["names"]
            presets = f"{jobs[left]['preset']}:{jobs[right]['preset']}"
            speed[str(jobs[left]["passes"])].append((deviation, key, presets))
            item["max_abs_cost_deviation"] = deviation
        if not valid:
            item["blocked"] = "one or more invalid pairs"
        elif len(pairs) < 4:
            item["blocked"] = "fewer than four paired rates"
        else:
            a = [rows[p["names"][0]] for p in pairs]
            b = [rows[p["names"][1]] for p in pairs]
            try:
                item["observed_curve_only"] = rd.rd_pair(
                    a,
                    b,
                    metrics=("xpsnr_y", "xpsnr_611", "psnr_y"),
                    match_work=True,
                )
            except (ValueError, ImportError) as err:
                item["blocked"] = str(err)
    fronts_by_cell = {
        cell: sorted(
            p["point"]
            for p in group.values()
            if not any(fronts.dominates(other, p) for other in group.values())
        )
        for cell, group in groups.items()
    }
    rival = jobs[plan["pairs"][0][0]]["engine"]
    caveats = {
        "svt": [
            "SVT v0.1 lacks explicit color signalling. Inputs use studio range.",
            "One CPU each. SVT lp=1 selects a configuration with multiple workers.",
        ],
        "nyav2": [
            "nyav2 does not report effective GOP or lookahead. Check requested settings separately."
        ],
        "avm": ["AVM --good uses its own lag policy. Examine the runtime settings per pass."],
    }
    return {
        "schema": 1,
        "suite_sha256": plan["suite_sha256"],
        "anchor": {"svt": "SVT-AV2", "avm": "AVM", "nyav2": "nyav2"}[rival],
        "test": "Splot stock",
        "matched_time": False,
        "decision": "diagnostic only",
        "gaps": [
            "Single trials. No A/A, balanced repetitions, paired intervals or leadership result.",
            "Different lookahead and mini-GOP policies. Effective Splot structure unverified.",
            *caveats[rival],
            "Latency, pass boundaries, drain and packet intervals require separate evidence.",
        ],
        "rows": rows,
        "failures": failures,
        "comparisons": points,
        "curves": summary,
        "preset_pairs_by_cost_gap": {
            count: [presets for _, _, presets in sorted(values)] for count, values in speed.items()
        },
        "cpu_neighbors": neighbors(candidates),
        "observed_fronts": fronts_by_cell,
    }
