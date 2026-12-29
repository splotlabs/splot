# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Runtime evidence for CLI encoders that launch each pass separately."""

import re
from fractions import Fraction

BINARIES = {"nyav2": "nyav2-release", "avm": "avmenc"}
SETTINGS = {"nyav2": (13, 12, 11, 10, 9, 8), "avm": (8, 7)}


def build(engine, checkout):
    if engine == "nyav2":
        return {
            "revision": "d388c2d2a2751dddd31ae99e79579c5301a203eb",
            "checkout": str((checkout / "nyav2").resolve()),
            "binary_sha256": "a246781938e929730f7ef9c3e18199e205f265b65c573694fa1319f86a74951b",
            "build_command": (
                "meson setup nyav2-release nyav2 --buildtype=release -Dcontracts=off "
                "-Dhardening=false -Db_lto=true -Db_lto_threads=1 && ninja -C nyav2-release -j1"
            ),
            "target_flags": "release, LTO, contracts off",
            "toolchain": "GCC 17-20261212-2, Meson 1.13.1, Ninja 1.13.2",
        }
    if engine == "avm":
        return {
            "revision": "f99a6bb5619da936c820f12783710ad4df81d2b8",
            "checkout": str((checkout / "avm-latest").resolve()),
            "binary_sha256": "2e4e1d867d925e5c05d8b8fa4033cf18334c8e86d4789af41e68a2feafc5f517",
            "build_command": (
                "cmake -S avm-latest -B avm-latest-build -DCMAKE_BUILD_TYPE=Release "
                "-DENABLE_DOCS=0 -DENABLE_EXAMPLES=0 -DENABLE_TESTS=0 -DENABLE_TOOLS=0 "
                "&& cmake --build avm-latest-build --target avmenc -j1"
            ),
            "target_flags": "Release with bundled TFLite",
            "toolchain": "GCC 14.2.0, CMake 3.31.10",
        }
    raise ValueError("unregistered separate-pass encoder")


def effective(job, logs, bits):
    count = job["passes"]
    if len(logs) != count:
        raise ValueError("missing pass log")
    if job["engine"] == "nyav2":
        sizes = []
        for log in logs:
            matches = re.findall(
                rf"^{job['frames']} pictures, (\d+) bytes in .*?, {job['threads']} threads, "
                r"stream digest [\da-f]+, reproducible$",
                log,
                re.MULTILINE,
            )
            if len(matches) != 1:
                raise ValueError("invalid nyav2 worker or picture summary")
            sizes.append(int(matches[0]))
        if not all(sizes) or sizes[-1] * 8 != bits:
            raise ValueError("nyav2 final byte count disagrees with IVF")
        return {
            "evidence": "Runtime worker, picture and byte counts. Other settings from argv.",
            "payload_bytes_by_pass": sizes,
            "threads": job["threads"],
            "passes": count,
        }
    if job["engine"] != "avm":
        raise ValueError("unsupported pass configuration")
    depth = job["depth"]
    fmt = {8: "I420", 10: "I42016"}[depth]
    fps = Fraction(job["fps"])
    expected = {
        "Codec": "AOMedia Project AV2 Encoder v1.0.0",
        "Input format": f"Y4M, {fmt}, {job['width']}x{job['height']}, {float(fps):.1f} FPS, {depth} bit",
        "Operating bit depth": str(depth),
        "Number of threads": str(job["threads"]),
        "Num of coding passes": str(count),
        "Key frame distance": str(job["keyint"]),
        "Encoder speed setting": f"{job['preset']} (cpu-used)",
    }
    lags = []
    for log in logs:
        for name, value in expected.items():
            if re.findall(rf"^{re.escape(name)}[ \t]*:[ \t]*(.*)$", log, re.MULTILINE) != [value]:
                raise ValueError("unexpected AVM " + name)
        lag = re.findall(r"^Lag in frames\s*:\s*(\d+)$", log, re.MULTILINE)
        if len(lag) != 1:
            raise ValueError("missing AVM lag")
        lags.append(int(lag[0]))
    rate = re.findall(r"^Summary:\s+([0-9.]+)\s+\|", logs[-1], re.MULTILINE)
    if len(rate) != 1 or abs(Fraction(rate[0]) - bits * fps / job["frames"] / 1000) > Fraction(
        1, 2_000_000
    ):
        raise ValueError("AVM summary differs from IVF")
    return {
        "evidence": "AVM verbose settings and achieved bitrate. Requested target from argv.",
        "lag_by_pass": lags,
        "runtime": expected,
        "passes": count,
    }
