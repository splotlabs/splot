# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Record native macOS context and optional process counters for kernel comparisons."""

import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile


TIME = "/usr/bin/time"
METHOD = "macos_time_l"
FIELDS = {"instructions": "instructions retired", "cycles": "cycles elapsed"}


def probe(*command, cwd=None):
    try:
        result = subprocess.run(command, cwd=cwd, env={**os.environ, "LC_ALL": "C"},
                                text=True, capture_output=True, timeout=10)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return result.stdout.strip() if result.returncode == 0 else None


def sysctl(name):
    return probe("/usr/sbin/sysctl", "-n", name)


def sysctl_flag(key):
    return {"0": False, "1": True}.get(sysctl(key))


def arm_features():
    return {name: sysctl_flag(key) for name, key in (
        ("neon", "hw.optional.neon"),
        ("dotprod", "hw.optional.arm.FEAT_DotProd"),
        ("i8mm", "hw.optional.arm.FEAT_I8MM"),
    )}


def qualification_reasons(context):
    reasons = []
    if context["chip"] != "Apple M2 Max":
        reasons.append("The host must have an Apple M2 Max.")
    if context["process_arch"] != "arm64" or context["translated"] is True:
        reasons.append("Run the comparison from a native arm64 process.")
    if context["host_features"]["neon"] is not True:
        reasons.append("The host must report NEON support.")
    if context["qualification_scope"] == "comparison":
        for side in ("before", "after"):
            if context["binary_architectures"].get(side) != "arm64":
                reasons.append(f"Build the {side} test binary for aarch64-apple-darwin.")
    return reasons


def context_snapshot():
    power = probe("/usr/bin/pmset", "-g", "live") or ""
    mode = re.search(r"^\s*powermode\s+(\d+)\s*$", power, re.MULTILINE)
    battery = probe("/usr/bin/pmset", "-g", "batt") or ""
    source = re.match(r"Now drawing from '([^']+)'", battery)
    return dict(power_source=source[1] if source else None,
                power_mode=int(mode[1]) if mode else None,
                load_average=list(os.getloadavg()))


def preflight(binaries, cwd=None):
    """Record host context and check the architecture of each supplied binary."""
    if platform.system() != "Darwin":
        return dict(status="unavailable", reasons=["Run this preflight on macOS."])
    archs = {}
    for side, binary in binaries.items():
        kind = probe("/usr/bin/file", "-Lb", "--", str(binary)) or ""
        match = re.fullmatch(r"Mach-O 64-bit executable (\w+)", kind)
        archs[side] = match[1] if match else None
    data = dict(
        system="Darwin",
        hardware_model=sysctl("hw.model"),
        chip=sysctl("machdep.cpu.brand_string"),
        os_version=probe("/usr/bin/sw_vers", "-productVersion"),
        os_build=probe("/usr/bin/sw_vers", "-buildVersion"),
        process_arch=platform.machine(),
        translated=sysctl_flag("sysctl.proc_translated"),
        binary_architectures=archs,
        qualification_scope="comparison" if binaries else "host",
        toolchain=probe("rustc", "-vV", cwd=cwd),
        host_features=arm_features(),
        worker_count=1,
        qos_policy="inherited without an override",
        launcher_nice=os.getpriority(os.PRIO_PROCESS, 0),
        placement="OS-managed",
        core_type="unknown",
        **context_snapshot(),
    )
    reasons = qualification_reasons(data)
    return {**data, "status": "unavailable" if reasons else "ok", "reasons": reasons}


def parse_time(raw):
    events = {}
    lines = [line.strip() for line in raw.splitlines()]
    for name, label in FIELDS.items():
        field = re.compile(rf"(.*?)(?:\s+|^){label}")
        values = [match[1] for line in lines if (match := field.fullmatch(line))]
        count = None
        if not values:
            status = "unavailable"
        else:
            if len(values) == 1 and re.fullmatch(r"[0-9]{1,20}", values[0]):
                value = int(values[0])
                if 0 < value < 2**64:
                    count = value
            status = "ok" if count is not None else "invalid"
        events[name] = dict(count=count, status=status, unit=name)
    return events


def event_summary(events):
    invalid = [name for name, row in events.items() if row["status"] == "invalid"]
    missing = [name for name, row in events.items() if row["status"] == "unavailable"]
    reasons = []
    if invalid:
        reasons.append(f"Invalid counter fields ({', '.join(invalid)}).")
    if missing:
        reasons.append(f"Missing counter fields ({', '.join(missing)}).")
    status = "invalid" if invalid else "unavailable" if missing else "ok"
    return status, " ".join(reasons)


def collect(command, env, preflight, _setup):
    """Wrap one prebuilt fixed-work child and keep the time output separate."""
    record = dict(method=METHOD, scope="process", raw="", events={})
    if not preflight or preflight.get("status") != "ok" or preflight.get("qualification_scope") != "comparison":
        reasons = preflight.get("reasons", []) if preflight else []
        return None, dict(record, status="unavailable",
                          reason=" ".join(reasons) or "Run the macOS preflight with both test binaries.")
    result = None
    try:
        with tempfile.TemporaryDirectory() as work:
            output = Path(work) / "time.txt"
            result = subprocess.run([TIME, "-l", "-o", str(output), *command],
                                    env={**env, "LC_ALL": "C"}, text=True, capture_output=True)
            if output.exists():
                record["raw"] = output.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        if result is not None:
            return result, dict(record, status="unavailable", diagnostic=result.stderr,
                                reason=f"Cannot collect the {TIME} report ({error.strerror}).")
        return None, dict(record, status="unavailable", reason=f"Cannot run {TIME} ({error.strerror}).")
    if result.returncode:
        child_failed = (record["raw"] or result.stdout or "command terminated abnormally" in result.stderr)
        failed = "The test child" if child_failed else TIME
        return result if child_failed else None, dict(
            record, status="invalid", reason=f"{failed} exited with status {result.returncode}.",
            diagnostic=result.stderr,
        )
    record["events"] = parse_time(record["raw"])
    status, reason = event_summary(record["events"])
    return result, dict(record, status=status, reason=reason)


def counter_delta(total_n, total_2n, calls):
    """Estimate process counters per call from matched positive N and 2N totals."""
    if not 1 <= calls <= (2**32 - 1) // 2:
        return dict(status="invalid", reason="Use a positive call count that permits 2N u32 calls.")
    records = (total_n, total_2n)
    if any(row.get("method") != METHOD or row.get("scope") != "process" for row in records):
        return dict(status="invalid", reason="The counter records use different methods or scopes.")
    if any(not row["events"] for row in records):
        status = "invalid" if any(row["status"] == "invalid" for row in records) else "unavailable"
        return dict(status=status, reason=" ".join(dict.fromkeys(row["reason"] for row in records
                                                                if row["reason"])))
    deltas = {}
    for name in FIELDS:
        first, second = (row["events"][name] for row in records)
        statuses = {first["status"], second["status"]}
        if statuses == {"ok"}:
            count = second["count"] - first["count"]
            deltas[name] = dict(status="ok", count=count) if count > 0 else dict(status="invalid")
        else:
            deltas[name] = dict(status="invalid" if "invalid" in statuses else "unavailable")
    status, reason = event_summary(deltas)
    if any(deltas[name]["status"] == "invalid" and
           all(row["events"][name]["status"] == "ok" for row in records) for name in FIELDS):
        reason = f"{reason} The 2N count must be greater than the N count."
    estimates = {f"{name}_per_call": row["count"] / calls
                 for name, row in deltas.items() if row["status"] == "ok"}
    if status == "ok":
        estimates["ipc"] = deltas["instructions"]["count"] / deltas["cycles"]["count"]
    return dict(status=status, reason=reason, **estimates)
