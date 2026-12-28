# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Read native hardware and power state without changing the host's policy."""

import os
import platform
import re
import subprocess
from pathlib import Path

CPU = Path("/sys/devices/system/cpu")


def read(path):
    try:
        return path.read_text().strip()
    except OSError:
        return None


def output(*args):
    try:
        result = subprocess.run(args, check=False, capture_output=True, text=True, timeout=10)
        return result.stdout.strip() if not result.returncode else None
    except (OSError, subprocess.TimeoutExpired):
        return None


def numbers(spec):
    result = []
    for group in spec.split(",") if spec else []:
        lo, _, hi = group.partition("-")
        result.extend(range(int(lo), int(hi or lo) + 1))
    return sorted(set(result))


def inventory():
    info = {
        "os": platform.system(),
        "version": platform.platform(),
        "arch": platform.machine(),
        "logical": os.cpu_count(),
        "python": platform.python_version(),
        "rustc": output("rustc", "-vV"),
        "cargo": output("cargo", "--version"),
    }
    if info["os"] == "Darwin":

        def sysctl(key):
            return output("sysctl", "-n", key)

        info.update(
            model=sysctl("machdep.cpu.brand_string"),
            memory=sysctl("hw.memsize"),
            performance=sysctl("hw.perflevel0.physicalcpu"),
            efficiency=sysctl("hw.perflevel1.physicalcpu"),
            translated=sysctl("sysctl.proc_translated"),
            features=sysctl("hw.optional.arm.FEAT_DotProd"),
            policy="macOS scheduler, no hard affinity",
            power=output("pmset", "-g", "custom"),
        )
    elif info["os"] == "Linux":
        first = (read(Path("/proc/cpuinfo")) or "").split("\n\n")[0]
        cpu = {
            k.strip(): v.strip()
            for k, v in (line.split(":", 1) for line in first.splitlines() if ":" in line)
        }

        def cores(name):
            return numbers(read(Path("/sys/bus/event_source/devices") / name / "cpus"))

        online = numbers(read(CPU / "online"))
        info.update(
            model=cpu.get("model name"),
            microcode=cpu.get("microcode"),
            features=cpu.get("flags", "").split(),
            online=online,
            memory=os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE"),
            allowed=sorted(os.sched_getaffinity(0)),
            smt=read(CPU / "smt/active"),
            performance=cores("cpu_core"),
            efficiency=cores("cpu_atom"),
            siblings={
                str(i): numbers(read(CPU / f"cpu{i}/topology/thread_siblings_list")) for i in online
            },
            policy=os.sched_getscheduler(0),
            quota=read(Path("/sys/fs/cgroup/cpu.max")),
        )
    else:
        raise ValueError("the timing runner requires Linux or macOS")
    return info


def placement(info, profile, workers, cpus):
    if workers not in ("1T", "4T", "all"):
        raise ValueError("unknown CPU budget")
    count = info["logical"] if workers == "all" else int(workers[0])
    if info["os"] == "Darwin":
        if cpus or workers == "all":
            raise ValueError("use scheduler placement and 1T or 4T on macOS")
    elif len(set(cpus)) != count or len(cpus) != count or not set(cpus).issubset(info["allowed"]):
        raise ValueError("invalid or unavailable CPU placement")
    if profile == "apple":
        if (info["os"], info["arch"], info["model"]) != ("Darwin", "arm64", "Apple M2 Max") or (
            info["translated"] not in ("0", None)
            or not info["performance"]
            or not info["efficiency"]
        ):
            raise ValueError("requires a native Apple M2 Max with known core mix")
    elif profile == "intel":
        if (
            info["os"] != "Linux"
            or info["arch"] != "x86_64"
            or "i7-12700H" not in (info["model"] or "")
            or "hypervisor" in info["features"]
        ):
            raise ValueError("requires a native Intel Core i7-12700H Linux host")
        if not info["performance"] or not info["efficiency"]:
            raise ValueError("P/E topology unavailable")
        if info.get("quota"):
            quota, period = info["quota"].split()
            if quota != "max" and int(quota) < count * int(period):
                raise ValueError("CPU quota is below requested budget")
        if workers == "all":
            if sorted(cpus) != info["online"]:
                raise ValueError("whole-CPU run must include every logical processor")
        elif any(
            i not in info["performance"]
            or len(set(cpus).intersection(info["siblings"][str(i)])) != 1
            for i in cpus
        ):
            raise ValueError("fixed placement must use distinct physical P-cores")
    elif profile != "development":
        raise ValueError("unknown host profile")
    return count


def readings(paths):
    return {str(p): read(p) for p in sorted(paths)}


def conditions():
    if platform.system() == "Darwin":
        battery = output("pmset", "-g", "batt")
        therm = output("pmset", "-g", "therm")
        warnings = re.findall(
            r"(?:Thermal_Level|Performance_Warning_Level)\s*=\s*(\d+)", therm or ""
        )
        limits = re.findall(r"CPU_(?:Speed|Scheduler)_Limit\s*=\s*(\d+)", therm or "")
        return {
            "ac": "AC Power" in battery if battery else None,
            "therm": therm,
            "battery": battery,
            "load": os.getloadavg(),
            "throttle": any(int(w) for w in warnings) or any(int(v) < 100 for v in limits),
        }
    supplies = Path("/sys/class/power_supply")
    ac = [read(p / "online") for p in supplies.glob("*") if read(p / "type") == "Mains"]
    limits = readings(Path("/sys/class/powercap").glob("intel-rapl:*/constraint_*_power_limit_uw"))
    temps = {
        str(p): int(value) / 1000
        for p in Path("/sys/class/hwmon").glob("hwmon*/temp*_input")
        if read(p.parent / "name") in ("coretemp", "x86_pkg_temp")
        and (value := read(p))
        and value.lstrip("-").isdigit()
    }
    return {
        "ac": "1" in ac if ac else None,
        "temperature_c": temps,
        "load": os.getloadavg(),
        "limits": limits,
        "no_turbo": read(CPU / "intel_pstate/no_turbo"),
        "governor": readings(CPU.glob("cpufreq/policy*/scaling_governor")),
        "counters": readings(CPU.glob("cpu*/thermal_throttle/*throttle_count")),
    }


def drift(before, after):
    faults = []
    if any(v.get("ac") is False for v in (before, after)):
        faults.append("off AC")
    if any(v.get("throttle") for v in (before, after)) or before.get("counters") != after.get(
        "counters"
    ):
        faults.append("thermal or scheduler limit")
    for field in ("ac", "limits", "no_turbo", "governor"):
        if before.get(field) != after.get(field):
            faults.append(f"{field} changed")
    return faults


def missing(info, state):
    fields = (
        ("therm",)
        if info["os"] == "Darwin"
        else ("governor", "counters", "temperature_c", "limits", "no_turbo")
    )
    gaps = [
        k
        for k in fields
        if not state.get(k)
        or (isinstance(state[k], dict) and any(v is None for v in state[k].values()))
    ]
    if state.get("ac") is None:
        gaps.append("AC state")
    if info["os"] == "Linux" and not info.get("microcode"):
        gaps.append("microcode")
    return gaps
