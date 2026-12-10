# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Linux CPU placement, activity, and hardware counters for kernel comparisons."""

import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile


CPU_ROOT = Path("/sys/devices/system/cpu")
PMU_ROOT = Path("/sys/bus/event_source/devices")
POWER_ROOT = Path("/sys/class/power_supply")
PMUS = {"p": "cpu_core", "e": "cpu_atom"}
EVENTS = ("cycles", "instructions")
PERF_SCOPE = "User mode in the exact test process and its inherited threads"


def read(path):
    try:
        return path.read_text().strip()
    except OSError:
        return None


def cpu_list(text):
    """Parse the range list used by Linux online, PMU, and sibling files."""
    cpus = set()
    for item in text.split(",") if text else ():
        if not re.fullmatch(r"[0-9]+(?:-[0-9]+)?", item):
            raise ValueError(f"Invalid CPU list item {item!r}.")
        bounds = [int(value) for value in item.split("-")]
        first, last = bounds[0], bounds[-1]
        if first > last:
            raise ValueError(f"Reversed CPU range {item!r}.")
        cpus.update(range(first, last + 1))
    return cpus


def read_cpu_list(path):
    try:
        return sorted(cpu_list(read(path)))
    except ValueError:
        return []


def read_int(path):
    value = read(path)
    return int(value) if value is not None and value.isdecimal() else None


def cpu_info(eligible):
    models = set()
    features = {}
    for block in (read(Path("/proc/cpuinfo")) or "").split("\n\n"):
        fields = dict(tuple(part.strip() for part in line.split(":", 1))
                      for line in block.splitlines() if ":" in line)
        processor = fields.get("processor")
        if processor in eligible:
            if fields.get("model name"):
                models.add(fields["model name"])
            elif fields.get("CPU implementer") and fields.get("CPU part"):
                models.add(f"ARM implementer {fields['CPU implementer']} part {fields['CPU part']}")
            flags = fields.get("flags") or fields.get("Features")
            if flags:
                features[processor] = set(flags.split())
    common = set.intersection(*features.values()) if features and features.keys() == eligible else None
    return sorted(models), sorted(common) if common is not None else None


def core_location(core_class, cpu, eligible, topology):
    placement = {"status": "unknown", "core_class": core_class, "requested_cpu": cpu}
    if core_class is None and cpu is None:
        return {**placement, "status": "unrequested"}
    if core_class not in PMUS:
        return {**placement, "reason": "Select P or E core placement."}
    if set(topology["p"]) & set(topology["e"]):
        return {**placement, "reason": "The P and E CPU lists overlap."}
    candidates = sorted(set(eligible) & set(topology[core_class]))
    if not candidates:
        return {**placement, "reason": "No allowed online CPU has the requested core class."}
    target = candidates[0] if cpu is None else cpu
    if target not in candidates:
        return {**placement, "reason": "The CPU override is outside the eligible core class."}
    root = CPU_ROOT / f"cpu{target}" / "topology"
    core_id = read_int(root / "core_id")
    package_id = read_int(root / "physical_package_id")
    siblings = read_cpu_list(root / "thread_siblings_list")
    if core_id is None or package_id is None or target not in siblings:
        return {**placement, "reason": "Linux could not identify the physical core or its SMT siblings."}
    return {**placement, "status": "selected", "cpu": target, "core_id": core_id,
            "package_id": package_id, "smt_siblings": siblings}


def power_snapshot(cpu):
    state = {}
    for supply in sorted(POWER_ROOT.glob("*")):
        if read(supply / "type") in ("Mains", "USB", "USB_C"):
            state.setdefault("external_power_online", []).append(read_int(supply / "online"))
    for name in ("intel_pstate/no_turbo", "cpufreq/boost"):
        value = read_int(CPU_ROOT / name)
        if value is not None:
            state[name] = value
    if cpu is None:
        return state
    root = CPU_ROOT / f"cpu{cpu}"
    state["frequency"] = {key: value for key in (
        "scaling_driver", "scaling_governor", "energy_performance_preference",
        "scaling_cur_freq", "scaling_min_freq", "scaling_max_freq",
    ) if (value := read(root / "cpufreq" / key)) is not None}
    state["thermal_throttle"] = {key: value for key in (
        "core_throttle_count", "package_throttle_count",
    ) if (value := read_int(root / "thermal_throttle" / key)) is not None}
    return state


def preflight(core_class=None, cpu=None):
    """Read host, topology, and power data without changing process affinity."""
    allowed = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else []
    online = read_cpu_list(CPU_ROOT / "online")
    eligible = set(allowed) & set(online)
    topology = {kind: read_cpu_list(PMU_ROOT / pmu / "cpus") for kind, pmu in PMUS.items()}
    placement = core_location(core_class, cpu, eligible, topology)
    models, features = cpu_info(set(map(str, eligible)))
    return {"platform": platform.system(), "architecture": platform.machine(), "kernel": platform.release(),
            "cpu_model": models, "available_features": features or [], "allowed_cpus": allowed, "online_cpus": online,
            "eligible_cpus": {kind: sorted(eligible & set(cpus)) for kind, cpus in topology.items()},
            "topology": topology, "topology_source": str(PMU_ROOT), "placement": placement,
            "power": power_snapshot(placement.get("cpu")),
            "warnings": [placement["reason"]] if placement["status"] == "unknown" else []}


def pin_options(host):
    """Set and verify affinity in the single-threaded runner's child before exec."""
    placement = host["placement"]
    if placement["status"] != "selected":
        return {}
    expected = {placement["cpu"]}

    def pin():
        os.sched_setaffinity(0, expected)
        if os.sched_getaffinity(0) != expected:
            raise RuntimeError("The child affinity differs from the selected CPU.")

    return {"preexec_fn": pin}


def cpu_snapshot():
    """Linux jiffies, excluding guest time already included in user/nice."""
    rows = (line.split() for line in (read(Path("/proc/stat")) or "").splitlines() if line.startswith("cpu"))
    return {row[0]: [int(value) for value in row[1:9]] for row in rows if len(row) >= 9}


def busy_percent(start, end, names):
    busy = {}
    for name in names:
        if name in start and name in end:
            delta = [b - a for a, b in zip(start[name], end[name])]
            total = sum(delta)
            if total > 0 and min(delta) >= 0:
                busy[name] = 100 * (1 - (delta[3] + delta[4]) / total)
    return busy


def activity_start(host):
    placement = host["placement"]
    target = placement.get("cpu")
    siblings = placement.get("smt_siblings", [])
    if target is None and len(host["allowed_cpus"]) == 1:
        target = host["allowed_cpus"][0]
        siblings = read_cpu_list(CPU_ROOT / f"cpu{target}" / "topology/thread_siblings_list")
    return {"cpu": target, "smt_siblings": siblings, "power": power_snapshot(target), "jiffies": cpu_snapshot()}


def activity_end(host, start):
    target = start["cpu"]
    siblings = start["smt_siblings"]
    cpus = sorted({target, *siblings}) if target is not None else []
    names = ["cpu", *(f"cpu{cpu}" for cpu in cpus)]
    stop = activity_start(host)
    busy = busy_percent(start["jiffies"], stop["jiffies"], names)
    warnings = []
    for name, percent in busy.items():
        if name not in ("cpu", f"cpu{target}") and percent > 0:
            warnings.append(f"SMT sibling {name} was {percent:.1f}% busy. Its activity can affect timing.")
    before = start["power"].get("thermal_throttle", {})
    after = stop["power"].get("thermal_throttle", {})
    throttle = {key: after[key] - before[key] for key in before.keys() & after.keys()}
    if any(value > 0 for value in throttle.values()):
        warnings.append("Linux recorded thermal throttling during the comparison.")
    return {"cpu": target, "smt_siblings": siblings, "busy_percent": busy,
            "power_before": start["power"], "power_after": stop["power"],
            "throttle_count_delta": throttle, "warnings": warnings}


def perf_setup(host):
    placement = host["placement"]
    result = {"collector": "perf stat", "scope": PERF_SCOPE, "status": "unavailable"}
    if placement["status"] != "selected":
        return {**result, "reason": "Select a CPU with verified P or E topology to collect perf counters."}
    pmu = PMUS[placement["core_class"]]
    result.update(pmu=pmu, events=[f"{pmu}/{event}/u" for event in EVENTS],
                  perf_event_paranoid=read(Path("/proc/sys/kernel/perf_event_paranoid")))
    executable = shutil.which("perf")
    if not executable:
        return {**result, "reason": "Linux perf is unavailable. Check that perf is on PATH."}
    try:
        version = subprocess.run([executable, "--version"], shell=False, capture_output=True, text=True, check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        return {**result, "reason": "Linux perf could not report its version.",
                "diagnostics": getattr(error, "stderr", None) or str(error)}
    return {**result, "status": "ready", "executable": executable, "version": version.stdout.strip()}


def parse_perf(output, pmu):
    """Read perf's semicolon format and reject mixed or multiplexed events."""
    events = {}
    invalid = []
    unavailable = []
    for line in output.splitlines():
        fields = [part.strip() for part in line.split(";")]
        if len(fields) < 3 or not fields[2] or not fields[0] or line.lstrip().startswith("#"):
            continue
        count, unit, label, *timing = fields
        match = re.fullmatch(r"([^/]+)/(cycles|instructions)/:?u", label)
        if not match or match[1] != pmu:
            invalid.append(f"Unexpected perf event {label!r}.")
            continue
        event = match[2]
        if event in events:
            invalid.append(f"Duplicate perf event {label!r}.")
            continue
        running_ns = int(timing[0]) if timing and timing[0].isdecimal() else None
        percent = timing[1] if len(timing) >= 2 else ""
        running_percent = float(percent) if re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", percent) else None
        events[event] = {"event": label, "count": int(count) if count.isdecimal() else None,
                         "unit": unit or event, "running_ns": running_ns, "running_percent": running_percent}
        if count in ("<not supported>", "<not counted>"):
            unavailable.append(f"Perf reports {label!r} as {count}.")
        elif not events[event]["count"] or unit not in ("", event) or not running_ns or running_percent is None:
            invalid.append(f"Perf event {label!r} lacks a valid count or running time.")
        elif running_percent != 100:
            invalid.append(f"Perf event {label!r} ran for {running_percent}% of its enabled time. Check multiplexing.")
    record = {"pmu": pmu, "events": events, "raw": output}
    if invalid:
        return {**record, "status": "invalid", "reason": " ".join(invalid)}
    if unavailable or set(events) != set(EVENTS):
        return {**record, "status": "unavailable", "reason": " ".join(unavailable) or "Perf did not report both events."}
    if events["cycles"]["running_ns"] != events["instructions"]["running_ns"]:
        return {**record, "status": "invalid", "reason": "The perf events did not run for the same duration."}
    return {**record, "status": "ok"}


def collect(command, env, host, setup):
    """Count the pinned fixed-work child independently of ordinary timing."""
    if setup["status"] != "ready":
        return None, setup
    events = "{" + ",".join(setup["events"]) + "}"
    try:
        with tempfile.TemporaryFile(mode="w+") as log:
            fd = log.fileno()
            process = subprocess.run([setup["executable"], "stat", "--no-scale", "--no-big-num", "-x", ";",
                                      "--log-fd", str(fd), "-e", events, "--", *command],
                                     shell=False, capture_output=True, text=True, pass_fds=(fd,),
                                     env={**env, "LC_ALL": "C", "PERF_CONFIG": "/dev/null"}, **pin_options(host))
            log.seek(0)
            output = log.read()
    except (OSError, subprocess.SubprocessError) as error:
        return None, {"status": "unavailable", "reason": "Perf could not start the pinned child.",
                      "diagnostics": str(error)}
    record = parse_perf(output, setup["pmu"])
    if process.returncode:
        if record["status"] == "ok" or re.search(r"^running [0-9]+ tests?$", process.stdout, re.MULTILINE):
            return process, {**record, "status": "invalid", "exit_status": process.returncode,
                             "reason": "The instrumented test child failed."}
        reason = "Perf exited before it delivered a successful sample."
        if re.search(r"permission|perf_event_paranoid|access to performance", output + process.stderr, re.IGNORECASE):
            reason = "Linux denied access to the requested perf events."
        return None, {**record, "status": "unavailable", "exit_status": process.returncode,
                      "reason": reason, "diagnostics": process.stderr}
    return process, record


def counter_delta(first, second, calls):
    """Derive per-call hardware counts from totals labeled N and 2N."""
    for record in (first, second):
        if record["status"] != "ok":
            return {"status": record["status"], "reason": record["reason"]}
    if first["pmu"] != second["pmu"] or calls < 1:
        return {"status": "invalid", "reason": "The counter pair has different PMUs or an invalid call count."}
    cycles, instructions = (second["events"][event]["count"] - first["events"][event]["count"] for event in EVENTS)
    if cycles <= 0 or instructions <= 0:
        return {"status": "invalid", "reason": "The fixed-work counter differences must be positive."}
    return {"status": "ok", "cycles_per_call": cycles / calls, "instructions_per_call": instructions / calls,
            "ipc": instructions / cycles}
