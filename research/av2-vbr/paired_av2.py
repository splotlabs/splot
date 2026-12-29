# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Independently repeat every close same-pass comparison in a locked AV2 screen."""

import argparse
import copy
import datetime
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(
    0, str((ROOT if (ROOT / "timing").is_dir() else ROOT.parent) / "timing")
)

import audit
import checkpoint
import host
import native
from native import campaign, digest, load, verify_input

import sweep_export as sweep
from tables import save


def choose(pairs, scores):
    chosen = []
    for left, right in pairs:
        a, b = scores[left], scores[right]
        if (
            a["engine"] == "splot"
            or b["engine"] != "splot"
            or a["passes"] != b["passes"]
        ):
            raise ValueError(
                "expected external anchor and Splot with equal pass counts"
            )
        if a["keys"] != b["keys"]:
            raise ValueError("different key placement")
        match = sweep.match.compare(a, b)
        if match["inside_single_sample_5pct"]:
            chosen.append([left, right])
    return chosen


def resolve(root, screens):
    if any(k.startswith("SPLOT_RND_") or k == "SPLOT_OBSERVE" for k in os.environ):
        raise ValueError("unexpected private experiment")
    context = load(root / "context.json")
    machine = host.inventory()
    harness = native.frozen.sources() | {
        "bracket": digest(sweep.bracket.__file__),
        "match": digest(sweep.match.__file__),
        "separate": digest(sweep.bracket.separate.__file__),
    }
    if context["machine"] != machine or harness != context["harness"]:
        raise ValueError("different hardware or measurement harness")
    chosen, jobs, scores, receipts = [], {}, {}, {}
    for screen in sorted(screens):
        if Path(screen).name != screen or screen in (".", "..") or screen in receipts:
            raise ValueError("invalid or duplicate screen")
        folder = root / screen
        plan = load(folder / "plan.json")
        manifest = load(folder / "campaign.json")
        sources = manifest["points"]
        if (
            plan["mode"] != "development"
            or any(j["split"] != "dev" for j in sources.values())
            or plan["manifest_sha256"] != digest(folder / "campaign.json")
            or plan["suite_sha256"] != native.suite_digest(plan, sources)
            or any(plan[k] != context[k] for k in ("builds", "tool_hashes", "cpus"))
        ):
            raise ValueError("screen mismatches the verified development plan")
        native.validate_manifest(plan, manifest, machine)
        screen_data = sweep.report(folder, plan, sources)
        if screen_data["failures"] or set(screen_data["rows"]) != set(sources):
            raise ValueError("use complete, successful operating point screens")
        for name, job, meta, build in native.verified_jobs(plan, manifest):
            data = sweep.check_cost(root, job, meta, build, context, name)
            if data != screen_data["rows"][name]:
                raise ValueError(f"{name} changed since direct trial")
            if name in jobs and (jobs[name] != job or scores[name] != data):
                raise ValueError("inconsistent point alias")
            scores[name], jobs[name] = data, job
        chosen.extend(choose(plan["pairs"], scores))
        receipts[screen] = {
            k: digest(folder / (k + ".json")) for k in ("plan", "campaign", "screen")
        }
    if not chosen or len(set(map(tuple, chosen))) != len(chosen):
        raise ValueError("empty or duplicated repeat list")
    for score in scores.values():
        for key in ("cpu_s", "wall_s", "peak_kib", "passes_cost"):
            score.pop(key, None)
        score["timing"] = "paired"
    lock = {
        "schema": 1,
        "screens": receipts,
        "pairs": chosen,
        "context": digest(root / "context.json"),
        "script": digest(__file__),
        "replay": digest(sweep.__file__),
    }
    return lock, machine, jobs, scores


def read_attempts(folder, names, jobs, scores, machine):
    history, trials, gaps = [], [], set()
    last_end = None
    for attempt in range(3):
        receipt = native.measure_attempt(
            folder, attempt, names, jobs, scores, machine, False
        )
        if not receipt or receipt != load(folder / f"attempt-{attempt}.json"):
            raise ValueError("missing or inconsistent process batch")
        history.append(receipt)
        gaps.update(receipt["gaps"])
        for phase in ("aa", "ab"):
            for pair, side in native.schedule():
                work = folder / f"{attempt}-{phase}-{pair}-{side}"
                if not work.exists():
                    continue
                point = names[int(phase == "ab" and side == "b")]
                entry = load(work / "trial.json")
                start = datetime.datetime.fromisoformat(entry["started"])
                end = datetime.datetime.fromisoformat(entry["ended"])
                if end < start or (last_end and start < last_end):
                    raise ValueError("concurrent or reordered trials")
                last_end = end
                snap = copy.deepcopy(scores[point])
                sweep.bracket.costs(work, jobs[point], snap, True, machine)
                if entry["point"] != point or entry.get("error"):
                    raise ValueError("unexpected or failed paired measurement")
                trials.append(
                    dict(
                        attempt=attempt,
                        phase=phase,
                        pair=pair,
                        side=side,
                        point=point,
                        warmup=pair == 0,
                        rejected=bool(receipt["faults"]),
                        trial_sha256=digest(work / "trial.json"),
                        ivf_sha256=entry["ivf_sha256"],
                        exe_sha256=entry["exe_sha256"],
                        stats_sha256=entry["stats_sha256"],
                        **{
                            k: entry[k]
                            for k in ("started", "ended", "cpu_s", "wall_s", "peak_kib")
                        },
                    )
                )
        if not receipt["faults"]:
            ab = receipt["ab"]
            sides = {
                s: dict(
                    scores[n], **ab[s], fps_total=scores[n]["frames"] / ab[s]["wall_s"]
                )
                for s, n in zip("ab", names, strict=True)
            }
            summary = native.compare(sides, ab)
            summary["gaps"].extend(sorted(gaps))
            summary["attempts"] = history
            audit.check_pair(folder, names, scores, summary, jobs)
            break
    else:
        summary = {
            "blocked": "no clean batch",
            "attempts": history,
            "gaps": sorted(gaps),
        }
    if len(list(folder.glob("*-*-*-*/trial.json"))) != len(trials) or len(
        list(folder.glob("attempt-*.json"))
    ) != len(history):
        raise ValueError("extra trial or unused attempt")
    return summary, trials


def reduce_pair(names, data):
    fields = (
        "wall_s",
        "cpu_s",
        "peak_kib",
        "actual_kbps",
        "xpsnr_y",
        "xpsnr_611",
        "worst_s_y",
        "last_s_y",
        "p95_jump_y",
        "p95_bits",
        "peak_bits",
    )
    attempts = data["attempts"]
    invalid, ok = "blocked" in data, data.get("matched_time", False)
    entry = {
        "rival": names[0],
        "splot": names[1],
        "status": "blocked" if invalid else ("within 5%" if ok else "unmatched"),
        "batches": len(attempts),
        "aa_noise": sweep.brief([i.get("aa", {}).get("aa_noise") for i in attempts]),
        "faults": sweep.brief([i["faults"] for i in attempts]),
        "guards": sweep.brief(data.get("guards", [])),
        "gaps": sweep.brief(data["gaps"]),
    }
    for s in "ab":
        for k in fields:
            entry[f"{s}_{k}"] = data.get(s, {}).get(k)
    for k in ("wall_s", "cpu_s", "peak_kib"):
        entry["ratio_" + k] = data.get("ratios", {}).get(k)
        entry["paired_" + k] = (
            None if invalid else attempts[-1]["ab"]["median_ratio"][k]
        )
    return entry


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arena", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("stage", choices=["plan", "run", "audit"])
    parser.add_argument("screens", nargs="*")
    parser.add_argument("--plan-sha256")
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--restart-interrupted")
    args = parser.parse_args()
    path = args.out / "repeat.json"
    if args.stage == "plan":
        if (
            args.out.exists()
            or args.resume
            or args.restart_interrupted
            or args.plan_sha256
        ):
            raise ValueError("need a fresh lock")
        plan, _, _, _ = resolve(args.arena, args.screens)
        args.out.mkdir()
        campaign.write_json(path, plan)
        print(digest(path), plan["pairs"])
        return
    if not args.plan_sha256 or digest(path) != args.plan_sha256 or args.screens:
        raise ValueError("pair list must be locked before timing")
    pinned = load(path)
    plan, machine, jobs, scores = resolve(args.arena, list(pinned["screens"]))
    if plan != pinned:
        raise ValueError("different input, binaries, software or host")
    journal = (
        checkpoint.Journal(args, args.out, "repeat", machine)
        if args.stage == "run"
        else None
    )
    pairs, processes = [], []
    for i, names in enumerate(plan["pairs"]):
        folder = args.out / str(i)
        receipt = folder / "result.json"
        if journal:
            data = native.paired(folder, names, jobs, scores, machine, journal)
            if not receipt.exists():
                campaign.write_json(receipt, data)
            if data != load(receipt):
                raise ValueError("earlier summary differs")
        replay, events = read_attempts(folder, names, jobs, scores, machine)
        if replay != load(receipt):
            raise ValueError("replay changed accepted costs")
        for n in names:
            verify_input(Path(jobs[n]["source"]), jobs[n]["input_sha256"])
        item = reduce_pair(names, replay)
        pairs.append(
            dict(
                plan_sha256=args.plan_sha256,
                id=i,
                result_sha256=digest(receipt),
                **item,
            )
        )
        processes.extend(dict(id=i, **v) for v in events)
        print(
            names,
            item["status"],
            item["batches"],
            item["paired_wall_s"],
            item["paired_cpu_s"],
            flush=True,
        )
    for suffix, data in (("pairs", pairs), ("trials", processes)):
        save(args.out / f"{args.stage}.{suffix}.csv", data, list(data[0]))


if __name__ == "__main__":
    main()
