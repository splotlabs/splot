# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Replay every title reservation from committed packet bytes and the observed probe."""

import argparse
import collections
import itertools
import json
import math
import re
from fractions import Fraction
from pathlib import Path

from campaign import write_json
from ledger_oracle import CAP, allocate, target
from traces import load


def expect(log, **expected):
    for k, v in expected.items():
        if log.get(k) != str(v):
            raise ValueError(f"{k} expected {v} got {log.get(k)} in {log}")


def blend(weights, mode):
    if mode == "probe":
        return weights
    if mode not in ("uniform", "0", "1", "2", "3", "4"):
        raise ValueError("unrecognized weights")
    total = sum(weights)
    if not total or mode in ("uniform", "0"):
        return [1] * len(weights)
    if mode == "4":
        return weights
    ratio = Fraction(int(mode), 4)
    n = len(weights)
    shares = (ratio * w / total + (1 - ratio) / n for w in weights)
    mass = [int(x * 4 * n * total) for x in shares]
    divisor = 1 << max(0, max(mass).bit_length() - 64)
    return [max(1, x // divisor) for x in mass]


def terminal(first, rules, log):
    """Reconstruct the only permitted change from raw, display-ordered observations."""
    weights = [r["bits"] for r in first]
    audit = [line for line in log.splitlines() if line.startswith("terminal-key ")]
    rule = rules.get("SPLOT_RND_END_KEY", "stock")
    if rule == "stock":
        if audit:
            raise ValueError("unexpected terminal adjustment")
        return weights
    if rule not in {"linear", "root"} or rules.get("SPLOT_RND_ANALYSIS", "encode") != "encode":
        raise ValueError("invalid coded terminal hypothesis")
    if any(i != r["display"] for i, r in enumerate(first)):
        raise ValueError("terminal input order")
    keys = [row for row in first if row["kind"] == "Key"]
    expected = "terminal-key unchanged"
    if len(keys) >= 2 and not keys[0]["display"] and all(r["flags"] & 512 for r in keys):
        start = keys[-1]["display"]
        length = len(weights) - start
        scale = Fraction(length, start - keys[-2]["display"])
        if scale < 1:
            mean = Fraction(sum(weights[:start]), start)
            room = weights[start] - math.ceil(mean)
            excess = sum(weights[start:]) - math.floor(mean * length)
            allowed = max(0, min(room, excess))
            base = 1 << 32
            kept = int(scale * base) if rule == "linear" else math.isqrt(int(scale * base**2))
            change = math.floor(allowed * (1 - Fraction(kept, base)))
            if change:
                weights[start] -= change
                expected = f"terminal-key at={start} weight={weights[start]}"
    if audit != [expected]:
        raise ValueError(f"terminal adjustment disagrees, expected {expected}")
    return weights


def repay(funds, weights, minimum, nominal, horizon):
    """Reconstruct each nominal correction from a static schedule, then re-price the tail."""
    if horizon <= 0 or len(nominal) != len(weights):
        raise ValueError("invalid nominal schedule")
    for i, original in enumerate(nominal):
        count = len(nominal) - i
        if count <= horizon or sum(minimum[i:]) > funds:
            yield from allocate(funds, weights[i:], minimum[i:])
            return
        delta = int(Fraction(funds - sum(nominal[i:]), horizon))
        grant = max(original // 4, min(2 * original, original + delta))
        high = min(CAP, funds - sum(minimum[i + 1 :]))
        low = min(CAP, max(minimum[i], funds - CAP * (count - 1)))
        grant = min(high, max(low, grant))
        yield grant
        funds -= grant


def replay(metadata, first, last, log):
    fps = Fraction(metadata["fps"])
    rate, period = metadata["target_kbps"], metadata["keyint"]
    rules = metadata["experiment"]
    mean = min(CAP, max(1, rate * 1000 * fps.denominator // fps.numerator))
    weights = blend(terminal(first, rules, log), rules.get("SPLOT_RND_WEIGHTS", "probe"))
    if rules["SPLOT_RND_ALLOC"] == "floor":
        minimum = [
            40 if not w else max(40, mean if i % period == 0 else mean // 8)
            for i, w in enumerate(weights)
        ]
    elif rules["SPLOT_RND_ALLOC"] == "book":
        minimum = [0] * len(weights)
    else:
        raise ValueError("unrecognized allocation")
    budget = target(rate, len(first), fps.numerator, fps.denominator)
    horizon = int(rules.get("SPLOT_RND_REPAY", "0"))
    schedule = list(allocate(budget, weights, minimum)) if horizon else []
    events = []
    active = {}
    charges = collections.Counter()
    expected = collections.Counter()
    for r in last:
        display = r["display"]
        if r["kind"] == "Display":
            expected[display, r["display_bits"]] += 1
        else:
            expected[display, r["bits"]] += 1
            if r["display_bits"]:
                expected[None, r["display_bits"]] += 1
    spent = next_start = 0
    opened = done = False
    for line in log.splitlines():
        if not line.startswith(("title ", "admit ", "bill ", "settle ")):
            continue
        event, *fields = line.split()
        info = dict(f.split("=", 1) for f in fields)
        if done or opened == (event == "title"):
            raise ValueError("out of order or ambiguous ledger")
        inflight = sum(active.values())
        funds = max(0, budget - spent - inflight)
        if event == "title":
            opened = True
            expect(
                info,
                frames=len(first),
                bits=budget,
                mass=sum(weights),
                floor=sum(minimum),
                excess=max(0, budget - CAP * len(weights)),
            )
        elif event == "admit":
            size = int(info["count"])
            total = sum(minimum[next_start:])
            expect(
                info,
                next=next_start,
                committed=spent,
                active=inflight,
                available=funds,
                minimum=total,
                missing=max(0, total - funds),
            )
            if not (0 < size <= int(info["forecast"]) <= len(first) - next_start):
                raise ValueError("invalid span")
            tail = funds, weights[next_start:], minimum[next_start:]
            policy = repay(*tail, schedule[next_start:], horizon) if horizon else allocate(*tail)
            grants = list(itertools.islice(policy, size))
            for i, grant in enumerate(grants, start=next_start):
                if last[i]["group"] != next_start or (
                    last[i]["kind"] != "Display" and last[i]["grant"] != grant
                ):
                    raise ValueError(
                        f"grant or group mismatch at {i}: expected {grant}, got {last[i]['grant']}"
                    )
                active[i] = grant
            events.append(
                {
                    "start": next_start,
                    "count": size,
                    "committed": spent,
                    "active": inflight,
                    "granted": sum(grants),
                    "remaining": budget - spent - sum(active.values()),
                    "floor_deficit": max(0, total - funds),
                }
            )
            next_start += size
        elif event == "bill":
            if info["index"] == "None":
                index, release = None, 0
            else:
                index = int(re.fullmatch(r"Some\((\d+)\)", info["index"])[1])
                if index not in active:
                    raise ValueError("no open reservation")
                release = active.pop(index)
            bits = int(info["bits"])
            charges[index, bits] += 1
            if charges[index, bits] > expected[index, bits]:
                raise ValueError("unrecognized committed payload")
            spent += bits
            balance = budget - spent - sum(active.values())
            expect(
                info,
                released=release,
                committed=spent,
                active=sum(active.values()),
                available=max(0, balance),
                overdraw=max(0, -balance),
            )
        else:
            done = True
            expect(
                info,
                committed=spent,
                packets=spent,
                active=0,
                remaining=0,
                overdraw=max(0, spent - budget),
            )
    if (
        not done
        or active
        or charges != expected
        or next_start != len(first)
        or spent != metadata["payload_bits"]
    ):
        raise ValueError("incomplete or inconsistent settlement")
    return {"target": budget, "committed": spent, "residual": budget - spent, "admissions": events}


def reconcile(root):
    metadata = json.loads((root / "scored.json").read_text())
    first, last = load(root)
    out = replay(metadata, first, last, (root / "encode1.stderr").read_text())
    write_json(root / "reconciled.json", out)
    return out


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("roots", nargs="+", type=Path)
    for root in cli.parse_args().roots:
        out = reconcile(root)
        print(root.name, out["target"], out["committed"], out["residual"], len(out["admissions"]))
