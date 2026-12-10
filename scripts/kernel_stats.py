# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Validate paired kernel observations and summarize complete rounds."""

import math
from statistics import median

from kernel_provenance import dump

from kernel_records import validate_identity


SIDES = ("before", "after", "control")
CPU_UNIT = "CPU ns/call"
WALL_UNIT = "ns/call"
SOFTWARE_UNIT = "software instructions/call"
MAX_CALLS = (2**32 - 1) // 2
MIN_CPU_NS = 100_000_000


def order(round_index, control):
    orders = ((0, 1, 2), (1, 2, 0), (2, 0, 1), (2, 1, 0), (0, 2, 1), (1, 0, 2))
    if not control:
        orders = ((0, 1), (1, 0))
    return orders[round_index % len(orders)]


def check_calls(calls):
    if type(calls) is not int or not 1 <= calls <= MAX_CALLS:
        raise ValueError("Select N such that N and 2N fit in positive u32 values.")


def fixed_value(total_n, total_2n, calls, unit):
    check_calls(calls)
    if any(type(total) is not int or total <= 0 for total in (total_n, total_2n)):
        raise ValueError("Both fixed-work totals must be positive integers.")
    delta = total_2n - total_n
    if delta <= 0:
        raise ValueError("The fixed-work difference must be positive. Increase --calls and repeat.")
    if unit == CPU_UNIT and delta < MIN_CPU_NS:
        raise ValueError("The CPU time difference is below 100 ms. Increase --calls and repeat.")
    return delta / calls


WORKLOAD_FIELDS = ("workload_id", "input_fingerprint", "descriptor")


def workload_identity(row):
    return tuple(dump(row.get(field)) for field in WORKLOAD_FIELDS)


def comparable(before, after):
    for key, left, right in zip(WORKLOAD_FIELDS, workload_identity(before), workload_identity(after)):
        if not before.get(key) or left != right:
            raise ValueError(f"The two fixtures differ or lack {key}.")


def implementation_source(row):
    return row["implementation"], row.get("implementation_kind", "unknown"), row.get("implementation_isa")


def same_implementation(before, after):
    """Compare implementation identities after the workload and binary match."""
    implementation = before["implementation"]
    if implementation in (None, "unknown") or implementation_source(before) != implementation_source(after):
        return False
    if before["production_dispatch"] != after["production_dispatch"]:
        return False
    if before["resolved_backend"] == after["resolved_backend"]:
        return True
    return before["production_dispatch"] is False and (
        implementation == "copy-only" or before.get("implementation_kind") in ("generic-simd", "native-simd"))


def percentile(values, fraction):
    """Use the nearest-rank definition for measured observations."""
    return sorted(values)[math.ceil(len(values) * fraction) - 1]


def validate_sample(record):
    value, unit, calls = (record[key] for key in ("value", "unit", "calls"))
    if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
        raise ValueError("Each observation must have a finite positive value.")
    if unit not in (WALL_UNIT, CPU_UNIT, SOFTWARE_UNIT):
        raise ValueError("Unknown observation unit.")
    if unit == WALL_UNIT:
        if record["contract"] is None:  # Older binaries print a rounded median.
            return
        batches = record["batch_ns"]
        if (type(calls) is not int or calls <= 0 or len(batches) != 9
                or any(type(total) is not int or total <= 0 for total in batches)):
            raise ValueError("Invalid wall-clock batch totals or call count.")
        expected = median(batches) / calls
    else:
        if record["fixed_order"] not in (["N", "2N"], ["2N", "N"]):
            raise ValueError("Invalid fixed-work order.")
        expected = fixed_value(record["total_N"], record["total_2N"], calls, unit)
    if value != expected:
        raise ValueError("The observation differs from its raw totals.")


def verdict(rows, changes, noise, pairs, repeats):
    if rows[0]["contract"] is None:
        return "exploratory", "Legacy labels do not establish equal work."
    identities = [row["contract"] for row in rows]
    if any(identity.get("implementation_kind") == "control"
           or identity["implementation"] == "copy-only" for identity in identities):
        return "control", "The comparison includes a control implementation."
    if any(identity["implementation"] in (None, "unknown") for identity in identities):
        return "inconclusive", "The fixture could not identify the implementation."
    if rows[0]["same_implementation"]:
        return "control", "Both sides use the same binary and implementation."
    unknown_source = any(implementation_source(identity)[1] == "unknown" for identity in identities)
    if unknown_source and len({
        (identity["implementation"], identity["resolved_backend"], identity["production_dispatch"])
        for identity in identities
    }) > 1:
        return "inconclusive", "An unknown source kind prevents attribution to different implementations."
    if noise is None or repeats < 2 or pairs % 6:
        return "inconclusive", "Use an A/A control and at least two repeats of complete six-round cycles."
    directions = set()
    for start in range(0, len(changes), pairs):
        sample = changes[start:start + pairs]
        effect = median(sample)
        if abs(effect) <= noise or sum(v * effect > 0 for v in sample) < math.ceil(5 * pairs / 6):
            return "inconclusive", "The paired changes lack a consistent direction above the A/A noise."
        directions.add("gain" if effect < 0 else "loss")
    if len(directions) != 1:
        return "inconclusive", "Independent repeats have opposite directions."
    reason = "Each repeat exceeds the A/A noise in the same direction."
    if unknown_source:
        reason += " The source kind is unknown. This verdict applies to the measured operation."
    return directions.pop(), reason


def paired_summary(samples, rows, pairs, repeats):
    before, after = samples[:2]
    changes = [100 * (b / a - 1) for a, b in zip(before, after)]
    aa = [100 * (c / a - 1) for a, c in zip(before, samples[2])] if len(samples) == 3 else []
    noise = percentile([abs(v) for v in aa], 0.9) if aa else None
    status, reason = verdict(rows, changes, noise, pairs, repeats)
    return dict(before=median(before), after=median(after), change_pct=median(changes),
                range_pct=[min(changes), max(changes)], aa_range_pct=[min(aa), max(aa)] if aa else None,
                aa_noise_pct=noise, rounds=len(before), repeats=repeats, verdict=status, reason=reason)


def counter_summary(sides, rows, pairs, repeats):
    if any("hardware" not in row for row in rows):
        raise ValueError("Missing hardware counter record.")
    first_count = None
    scopes = set()
    deltas = []
    for row in rows:
        record = row["hardware"]
        delta = record["delta"]
        if "N" in record or "2N" in record:
            count = record["calls"]
            check_calls(count)
            if row["unit"] == CPU_UNIT and row["calls"] != count:
                raise ValueError("The hardware and CPU time measurements must use the same fixed call count.")
            if (first_count is not None and count != first_count
                    or record["order"] not in (["N", "2N"], ["2N", "N"])):
                raise ValueError("The fixed-work counter call count or order changed.")
            first_count = count
            n, twice = record["N"], record["2N"]
            for item in (n, twice):
                if item.get("events") and isinstance(item["events"], dict):
                    scopes.add((item.get("method"), item.get("scope"), item.get("pmu")))
            if n.get("method") == "macos_time_l":
                import kernel_macos as provider
                for item in (n, twice):
                    if item["events"] or item["status"] == "ok":
                        parsed = provider.parse_time(item["raw"])
                        status, reason = provider.event_summary(parsed)
                        if (parsed != item["events"] or status != item["status"] or reason != item["reason"]):
                            raise ValueError("The saved macOS events or status differ from the counter output.")
            else:
                import kernel_linux as provider
                for item in (n, twice):
                    if item["status"] == "ok" or (item.get("events") and "exit_status" not in item
                                                  and isinstance(item["events"], dict)):
                        parsed = provider.parse_perf(item["raw"], item["pmu"])
                        if any(parsed.get(k) != item.get(k) for k in ("events", "status", "reason")):
                            raise ValueError("The saved perf events or status differ from the counter output.")
            if provider.counter_delta(n, twice, count) != delta:
                raise ValueError("The per-call hardware estimate differs from its fixed-work totals.")
        elif delta["status"] != "unavailable":
            raise ValueError("A hardware counter result requires two raw totals.")
        deltas.append(delta)
    if len(scopes) > 1:
        raise ValueError("The hardware counter method, scope or PMU changed between runs.")
    bad = [delta for delta in deltas if delta["status"] != "ok"]
    status = "invalid" if any(d["status"] == "invalid" for d in bad) else "unavailable"
    result = {"status": status if bad else "ok", "reasons": sorted({d["reason"] for d in bad})}
    for metric in ("cycles_per_call", "instructions_per_call", "ipc"):
        if not all(metric in delta for delta in deltas):
            continue
        samples = [[r["hardware"]["delta"][metric] for r in side] for side in sides]
        summary = paired_summary(samples, rows, pairs, repeats)
        if summary["verdict"] in ("gain", "loss"):
            summary["verdict"] = "lower" if summary["verdict"] == "gain" else "higher"
        for label, values in zip(("before", "after"), samples):
            summary[f"{label}_range"] = [min(values), max(values)]
        result[metric] = summary
    return result


def summarize(records, control, pairs, repeats):
    if type(pairs) is not int or pairs < 2 or type(repeats) is not int or repeats < 1:
        raise ValueError("Invalid number of rounds or repeats.")
    groups = {}
    for record in records:
        if not isinstance(record, dict) or type(record["same_implementation"]) is not bool:
            raise ValueError("Invalid kernel observation.")
        if type(record["schema_version"]) is not int or record["schema_version"] != 1:
            raise ValueError("Unknown kernel observation schema.")
        if record["contract"] is not None:
            validate_identity(record["contract"], require_parity=True)
        validate_sample(record)
        name = record["case"]
        r, p, pos = (record[k] for k in ("repeat", "round", "position"))
        if any(type(v) is not int for v in (r, p, pos)):
            raise ValueError("Invalid round coordinates.")
        expected = order(p - 1, control)
        if not (1 <= r <= repeats and 1 <= p <= pairs and 1 <= pos <= len(expected)):
            raise ValueError("Unexpected repeat, round or position.")
        if SIDES[expected[pos - 1]] != record["side"]:
            raise ValueError("The measured side differs from its scheduled position.")
        by_round = groups.setdefault(name, {})
        key = (r, p, expected[pos - 1])
        if key in by_round:
            raise ValueError("Duplicate observation for a side in a round.")
        by_round[key] = record
    if not groups:
        raise ValueError("No complete kernel observations.")
    results = []
    for name, by_round in sorted(groups.items()):
        width = 3 if control else 2
        if len(by_round) != repeats * pairs * width:
            raise ValueError(f"Incomplete rounds for {name}.")
        rows = [by_round[k] for k in sorted(by_round)]
        sides = [rows[i::width] for i in range(width)]
        before, after = sides[0][0], sides[1][0]
        if bool(before["contract"]) != bool(after["contract"]):
            raise ValueError("The two sides use different fixture schemas.")
        if before["contract"]:
            comparable(before["contract"], after["contract"])
        unit = before["unit"]
        for side in sides:
            reference = side[0] if side[0]["side"] != "control" else before
            expected = dump(reference["contract"])
            for row in side:
                observed = dump(row["contract"])
                if (observed != expected or row["selector"] != reference["selector"]
                        or row["unit"] != unit or row["same_implementation"] != before["same_implementation"]):
                    raise ValueError("Fixture identity or unit changed during a comparison.")
                if row["contract"]:
                    if row["selector"] != row["contract"]["selector"] or name != row["contract"]["workload_id"]:
                        raise ValueError("The observation and fixture identities differ.")
                elif name != row["selector"]:
                    raise ValueError("The legacy observation and selector differ.")
                if unit != WALL_UNIT and row["calls"] != before["calls"]:
                    raise ValueError("Both sides must use the same fixed call count.")
        samples = [[row["value"] for row in side] for side in sides]
        result = dict(case=name, unit=unit, **paired_summary(samples, rows, pairs, repeats))
        a, b = samples[:2]
        if len(a) >= 10:
            result.update(before_p10=percentile(a, 0.1), after_p10=percentile(b, 0.1),
                          before_min=min(a), after_min=min(b))
        descriptor = before["contract"]["descriptor"] if before["contract"] else {}
        for label in ("before", "after"):
            if unit in (WALL_UNIT, CPU_UNIT):
                for work_unit in ("block", "pixel", "sample", "coefficient"):
                    amount = descriptor.get(f"{work_unit}s_per_call")
                    if amount is not None:
                        if type(amount) is not int or amount <= 0:
                            raise ValueError(f"Invalid {work_unit} count.")
                        result[f"{label}_per_{work_unit}"] = result[label] / amount
                if unit == WALL_UNIT and descriptor.get("pixels_per_call"):
                    result[f"{label}_mpx_s"] = 1000 * descriptor["pixels_per_call"] / result[label]
        if any("hardware" in r for r in rows):
            result["hardware"] = counter_summary(sides, rows, pairs, repeats)
        results.append(result)
    return results
