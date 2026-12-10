# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Read case records from a single-worker libtest invocation with --nocapture."""

import json
import re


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
        if not line.startswith("SPLOT_KERNEL_RECORD\t"):
            continue
        if active is None or (test is not None and active != test):
            raise SystemExit(f"Unexpected libtest record in {active!r}. Expected {test!r}.")
        fields = line.split("\t")
        if len(fields) < 12:
            raise SystemExit(f"Incomplete kernel record in {active}.")
        (_, target, selector, workload, description, digest, requested, resolved,
         implementation, dispatch, mode, *result) = fields
        if not selector or not target or (suite is not None and target != suite):
            raise SystemExit(f"Unexpected kernel identity: {target!r} / {selector!r}.")
        key = (target, selector)
        if key in seen:
            raise SystemExit(f"Duplicate kernel selector in {target}: {selector}")
        seen.add(key)
        try:
            descriptor = json.loads(description) if description else None
            if workload:
                if (not isinstance(descriptor, dict) or type(descriptor.get("version")) is not int
                        or descriptor["version"] != 1 or not re.fullmatch(r"fnv1a64:[0-9a-f]{16}", digest)
                        or dispatch not in ("true", "false") or not all((requested, resolved, implementation))):
                    raise ValueError("Invalid fixture contract")
            elif any((description, digest, dispatch)) or (requested, resolved, implementation) != ("unknown",) * 3:
                raise ValueError("Incomplete fixture contract")
            row = {
                "suite": target, "test": active, "selector": selector, "workload_id": workload or None,
                "descriptor": descriptor, "input_fingerprint": digest or None,
                "requested_policy": requested, "resolved_backend": resolved, "implementation": implementation,
                "production_dispatch": dispatch == "true" if dispatch else None, "mode": mode,
            }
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
                if mode == "verify" and (descriptor is None or descriptor.get("parity") is not True):
                    raise ValueError("This fixture has no parity check")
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
