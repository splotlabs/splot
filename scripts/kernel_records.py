# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Read case records from a single-worker libtest invocation with --nocapture."""

import json
import re


def source_name(row):
    kind = row.get("implementation_kind", "unknown")
    isa = row.get("implementation_isa")
    return f"{kind} ({isa})" if isa else kind


def confirms_policy(row, policy):
    return row["requested_policy"] == policy and (policy == "auto" or row["resolved_backend"] == policy)


def validate_identity(row, require_parity=False):
    if not isinstance(row, dict):
        raise ValueError("Invalid fixture contract.")
    for field in ("suite", "test", "selector", "requested_policy", "resolved_backend", "implementation"):
        if not isinstance(row.get(field), str) or not row[field]:
            raise ValueError(f"Invalid fixture identity field {field}.")
    kind = row.get("implementation_kind", "unknown")
    isa = row.get("implementation_isa")
    if kind not in ("unknown", "generic-simd", "native-simd", "packed", "scalar", "reference", "control", "composite"):
        raise ValueError("Invalid kernel implementation kind.")
    if kind in ("generic-simd", "native-simd"):
        if not isinstance(isa, str) or not isa or isa == "unknown" or any(c.isspace() for c in isa):
            raise ValueError("A SIMD source requires its instruction set.")
    elif isa is not None:
        raise ValueError("Unexpected instruction set for this kernel source.")
    descriptor = row["descriptor"]
    if row["workload_id"] is None:
        if (kind != "unknown" or any(row[k] is not None for k in ("descriptor", "input_fingerprint", "production_dispatch"))
                or any(row[k] != "unknown" for k in ("requested_policy", "resolved_backend", "implementation"))):
            raise ValueError("Incomplete fixture contract.")
        if require_parity:
            raise ValueError("This fixture has no parity check.")
        return
    if (not isinstance(row["workload_id"], str) or not row["workload_id"]
            or not isinstance(descriptor, dict) or type(descriptor.get("version")) is not int
            or descriptor["version"] != 1 or type(row["production_dispatch"]) is not bool
            or not isinstance(row["input_fingerprint"], str)
            or not re.fullmatch(r"fnv1a64:[0-9a-f]{16}", row["input_fingerprint"])):
        raise ValueError("Invalid fixture contract.")
    if require_parity and descriptor.get("parity") is not True:
        raise ValueError("This fixture has no parity check.")


def records(stdout, suite=None, test=None):
    rows = []
    seen = set()
    active = None
    for line in stdout.splitlines():
        header = re.match(r"^test (\S+) \.\.\. (.*)$", line)
        if header:
            active, line = header.groups()
        if line in ("ok", "FAILED", "ignored") or line.startswith("test result:"):
            active = None
        if not line.startswith(("SPLOT_KERNEL_RECORD\t", "SPLOT_KERNEL_RECORD_V2\t")):
            continue
        if active is None or (test is not None and active != test):
            raise SystemExit(f"Unexpected libtest record in {active!r}. Expected {test!r}.")
        fields = line.split("\t")
        if len(fields) < 12:
            raise SystemExit(f"Incomplete kernel record in {active}.")
        (_, target, selector, workload, description, digest, requested, resolved,
         implementation, dispatch, *payload) = fields
        if fields[0] == "SPLOT_KERNEL_RECORD_V2":
            if len(payload) < 4:
                raise SystemExit(f"Incomplete kernel source record in {active}.")
            kind, isa, *payload = payload
        else:
            kind, isa = "unknown", ""
        mode, *result = payload
        if not selector or not target or (suite is not None and target != suite):
            raise SystemExit(f"Unexpected kernel identity: {target!r} / {selector!r}.")
        key = (target, selector)
        if key in seen:
            raise SystemExit(f"Duplicate kernel selector in {target}: {selector}")
        seen.add(key)
        try:
            descriptor = json.loads(description) if description else None
            if not workload and description:
                raise ValueError("Incomplete fixture contract.")
            if dispatch not in ("true", "false", ""):
                raise ValueError("Invalid production dispatch field.")
            row = {
                "suite": target, "test": active, "selector": selector, "workload_id": workload or None,
                "descriptor": descriptor, "input_fingerprint": digest or None,
                "requested_policy": requested, "resolved_backend": resolved, "implementation": implementation,
                "implementation_kind": kind, "implementation_isa": isa or None,
                "production_dispatch": dispatch == "true" if dispatch else None, "mode": mode,
            }
            validate_identity(row, require_parity=(mode == "verify"))
            if not workload:
                row["limitation"] = "This fixture has no workload contract."
            elif implementation == "unknown":
                row["limitation"] = "This fixture cannot confirm the implementation."
            if mode in ("time", "screen"):
                count, samples = result
                batches = json.loads(samples)
                if (not isinstance(batches, list) or len(batches) != 9
                        or any(type(n) is not int or n <= 0 for n in batches)):
                    raise ValueError("Invalid elapsed batch times")
                row.update(calls_per_batch=int(count), batch_ns=batches)
            elif mode == "fixed":
                count, = result
                row["calls"] = int(count)
            elif mode in ("verify", "list", "smoke"):
                if result != [""]:
                    raise ValueError("Unexpected result fields")
            else:
                raise ValueError(f"Unknown result mode {mode!r}")
            if not 1 <= row.get("calls", row.get("calls_per_batch", 1)) <= 2**32 - 1:
                raise ValueError("Invalid call count")
        except (ValueError, TypeError) as error:
            raise SystemExit(f"{active} / {selector}: {error}") from error
        rows.append(row)
    return rows


def exact_record(stdout, selector, suite=None, test=None):
    rows = records(stdout, suite, test)
    if len(rows) != 1 or rows[0]["selector"] != selector:
        found = [row["selector"] for row in rows]
        raise SystemExit(f"Expected one exact kernel selector {selector!r}. Found {found!r}.")
    return rows[0]
