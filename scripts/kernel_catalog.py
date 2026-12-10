# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Save or read native kernel discovery records with build provenance."""

import os
import platform
import re
import subprocess
import sys
import tomllib

from pathlib import Path

from kernel_inventory import load_declarations, validate_declared_rows
from kernel_provenance import dump, file_digest, load
from kernel_records import validate_identity


def clean_revision(root):
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

    if any(entry[0].islower() or entry[0] == "S"
           for entry in git("ls-files", "-v", "-z", "--cached").split("\0") if entry):
        raise ValueError("Clear assume-unchanged and skip-worktree before exporting a catalog.")
    if git("status", "--porcelain", "--untracked-files=all"):
        raise ValueError("Use a clean checkout. Save the catalog outside the checkout.")
    return git("rev-parse", "HEAD")


# Only these compiler values and Cargo profile options can appear as plain text in an export.
_CODEGEN = r"(?:target-cpu|target-feature|opt-level|debuginfo|codegen-units|lto|embed-bitcode|panic|strip|overflow-checks|debug-assertions)"
_FLAGS = re.compile(rf"(?:-C *{_CODEGEN}=[A-Za-z0-9_.,+\-]+(?: +|$))*")
_PROFILE_OPTION = r"(?:BUILD_OVERRIDE_)?(?:OPT_LEVEL|DEBUG|SPLIT_DEBUGINFO|STRIP|DEBUG_ASSERTIONS|OVERFLOW_CHECKS|LTO|PANIC|INCREMENTAL|CODEGEN_UNITS|RPATH)"


def public_override(key, value):
    if key.endswith("RUSTFLAGS"):
        flags = value.replace("\x1f", " ") if key == "CARGO_ENCODED_RUSTFLAGS" else value
        return _FLAGS.fullmatch(flags)
    return re.fullmatch(r"[0-9]+|s|z|true|false|none|limited|full|line-(?:tables|directives)-only|"
                        r"off|thin|fat|packed|unpacked|debuginfo|symbols|abort|unwind", value)


def build_overrides(root, target):
    from kernel_revision import digest

    profiles = tomllib.loads((root / "Cargo.toml").read_text()).get("profile", {})
    names = {p.upper().replace("-", "_") for p in ("bench", "dev", "release", "test", *profiles)}
    pattern = re.compile(rf"CARGO_PROFILE_(?:{'|'.join(map(re.escape, names))})_{_PROFILE_OPTION}")
    flag_names = ("CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS")
    first = next((name for name in flag_names if name in os.environ), None)
    target_flags = "CARGO_TARGET_" + target.upper().replace("-", "_") + "_RUSTFLAGS"
    flags = {first} if first else {"CARGO_BUILD_RUSTFLAGS", target_flags}
    settings = {}
    for key, value in os.environ.items():
        if key in flags or key == "CARGO_INCREMENTAL" or pattern.fullmatch(key):
            settings[key] = value if public_override(key, value) else "sha256:" + digest(value.encode())
    return settings


# Individual OS flags. The stronger fearless_simd level is established by its Rust token.
_CPU_FLAGS = {
    "aarch64": {"neon": "asimd", "dotprod": "asimddp", "i8mm": "i8mm"},
    "x86_64": {name: name for name in ("sse2", "popcnt", "avx2", "avx512f")},
}


def host_info(root):
    rustc = subprocess.check_output([os.environ.get("RUSTC", "rustc"), "-vV"], cwd=root, text=True).strip()
    match = re.search(r"^host: (\S+)$", rustc, re.MULTILINE)
    arch = platform.machine().lower()
    arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(arch, arch)
    if not match or match[1].split("-", 1)[0] != arch:
        raise ValueError("Use a Rust toolchain for the native CPU architecture.")
    host = {}
    if sys.platform == "linux":
        from kernel_linux import cpu_info

        affinity = sorted(os.sched_getaffinity(0))
        cpu, flags = cpu_info(set(map(str, affinity)))
        host["affinity_cpus"] = affinity
        host["host_features"] = {name: (flag in flags if flags is not None else None)
                                 for name, flag in _CPU_FLAGS.get(arch, {}).items()}
    elif sys.platform == "darwin":
        from kernel_macos import arm_features, sysctl, sysctl_flag

        if sysctl("sysctl.proc_translated") == "1":
            raise ValueError("Run catalog discovery from a native process.")
        cpu = [sysctl("machdep.cpu.brand_string")]
        if arch == "aarch64":
            host["host_features"] = arm_features()
        elif arch == "x86_64":
            host["host_features"] = {name: sysctl_flag("hw.optional." + ("avx2_0" if name == "avx2" else name))
                                     for name in _CPU_FLAGS[arch]}
    else:
        cpu = [platform.processor()]
    if not cpu or not all(cpu):
        raise ValueError("Cannot identify the CPU for this catalog.")
    return {**host, "target": match[1], "cpu": cpu, "rustc": rustc}


def producer(root, profile):
    from kernel_revision import config_hashes

    host = host_info(root)
    return {
        **host, "revision": clean_revision(root),
        "profile": profile, "artifacts": {},
        "config_sha256": config_hashes(root), "overrides": build_overrides(root, host["target"]),
    }


def binary_digests(binaries):
    return {suite: file_digest(Path(binary)) for suite, binary in binaries.items()}


def snapshot(root, source, binaries, rows):
    if clean_revision(root) != source["revision"]:
        raise ValueError("The source revision changed during discovery. Repeat the command.")
    if "affinity_cpus" in source and sorted(os.sched_getaffinity(0)) != source["affinity_cpus"]:
        raise ValueError("The CPU affinity changed during discovery. Repeat the command.")
    if binary_digests(binaries) != source["binaries"]:
        raise ValueError("A suite binary changed during discovery. Repeat the command.")
    return {"version": 2, "producer": source, "cases": rows}


def validate_host(source):
    arch = source["target"].split("-", 1)[0]
    affinity = source.get("affinity_cpus")
    if "affinity_cpus" in source and (
            "-linux-" not in source["target"] or not isinstance(affinity, list) or not affinity
            or not all(type(cpu) is int and cpu >= 0 for cpu in affinity) or affinity != sorted(set(affinity))):
        raise ValueError("Invalid catalog CPU affinity.")
    if "host_features" in source:
        flags = source["host_features"]
        if (not isinstance(flags, dict) or not flags.keys() <= _CPU_FLAGS.get(arch, {}).keys()
                or any(value is not None and type(value) is not bool for value in flags.values())
                or ("-linux-" in source["target"] and affinity is None)):
            raise ValueError("Invalid catalog CPU feature evidence.")


def validate_build(source):
    target = source["target"].upper().replace("-", "_")
    allowed = {"RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS",
               "CARGO_INCREMENTAL", f"CARGO_TARGET_{target}_RUSTFLAGS"}
    if (not isinstance(source["config_sha256"], list)
            or not all(re.fullmatch(r"[0-9a-f]{64}", item) for item in source["config_sha256"])
            or not isinstance(source["overrides"], dict)
            or any(key not in allowed and not re.fullmatch(rf"CARGO_PROFILE_[A-Z0-9_]+_{_PROFILE_OPTION}", key)
                   for key in source["overrides"])
            or not all(isinstance(value, str) and (re.fullmatch(r"sha256:[0-9a-f]{64}", value)
                                                   or public_override(key, value))
                       for key, value in source["overrides"].items())
            or not isinstance(source["artifacts"], dict) or source["artifacts"].keys() != source["binaries"].keys()):
        raise ValueError("Invalid catalog build settings.")
    for artifact in source["artifacts"].values():
        profile = artifact["profile"]
        if (not isinstance(artifact["features"], list) or not all(isinstance(v, str) for v in artifact["features"])
                or profile["opt_level"] not in ("0", "1", "2", "3", "s", "z")
                or type(profile["debuginfo"]) not in (int, str, type(None))
                or profile["debuginfo"] not in (0, 1, 2, None, "line-directives-only", "line-tables-only")
                or type(profile["debug_assertions"]) is not bool or type(profile["overflow_checks"]) is not bool
                or profile["test"] is not True):
            raise ValueError("Invalid Cargo artifact profile or features.")


def validate_catalog_isa(row, target):
    """Check ISA family consistency without inferring which CPU features are available."""
    isa = row.get("implementation_isa")
    if isa is None:
        return
    arch = target.partition("-")[0]
    features = set(isa.split("+"))
    requires_arm = not features.isdisjoint({"neon", "dotprod", "i8mm"})
    requires_x86 = not features.isdisjoint({"sse2", "sse4.2", "avx2", "avx512"})
    if ((requires_arm and not arch.startswith(("aarch64", "arm", "thumb")))
            or (requires_x86 and not re.fullmatch(r"x86(?:_64h?)?|i[3-6]86", arch))):
        raise ValueError(f"{row['selector']}: ISA {isa!r} is incompatible with producer target {target!r}.")


def read_catalogs(paths, suites, declarations=None):
    if declarations is None:
        declarations = load_declarations(Path(__file__).resolve().parents[1])
    revision = None
    seen = set()
    for path in paths:
        try:
            if not path.is_file():
                raise ValueError("Use a regular catalog file.")
            catalog = load(path.read_bytes())
            source = catalog["producer"]
            if (type(catalog["version"]) is not int or catalog["version"] not in (1, 2)
                    or not isinstance(catalog["cases"], list)
                    or not isinstance(source["cpu"], list) or not source["cpu"]
                    or not all(isinstance(part, str) and part.strip() for part in source["cpu"])
                    or not all(isinstance(source[key], str) and source[key].strip()
                               for key in ("profile", "rustc", "target"))
                    or not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", source["revision"])
                    or not isinstance(source["binaries"], dict)
                    or not source["binaries"]
                    or any(suite not in suites or not re.fullmatch(r"[0-9a-f]{64}", digest)
                           for suite, digest in source["binaries"].items())):
                raise ValueError("Invalid catalog provenance.")
            validate_host(source)
            if catalog["version"] == 2:
                validate_build(source)
            if revision is not None and revision != source["revision"]:
                raise ValueError("Use catalogs from the same source revision.")
            revision = source["revision"]
            origin = {key: source[key] for key in ("revision", "target", "cpu", "profile", "rustc")}
            origin["host_features"] = source.get("host_features")
            if "affinity_cpus" in source:
                origin["affinity_cpus"] = source["affinity_cpus"]
            selectors = set()
            for row in catalog["cases"]:
                if isinstance(row, dict) and "producer" in row:
                    raise ValueError("Unexpected nested producer metadata in catalog case.")
                validate_identity(row)
                validate_catalog_isa(row, source["target"])
                validate_declared_rows([row], declarations, default_target=source["target"])
                if row["mode"] != "list" or row["suite"] not in source["binaries"]:
                    raise ValueError("Expected a discovery record with a producer binary.")
                key = (row["suite"], row["selector"])
                if key in selectors:
                    raise ValueError(f"Duplicate kernel selector in {row['suite']}: {row['selector']}")
                selectors.add(key)
                binary = source["binaries"][row["suite"]]
                details = {**origin, "binary_sha256": binary}
                if catalog["version"] == 2:
                    details.update(config_sha256=source["config_sha256"], overrides=source["overrides"],
                                   artifact=source["artifacts"][row["suite"]])
                result = {**row, "producer": details}
                identity = dump(result)
                if identity not in seen:
                    seen.add(identity)
                    yield result
        except (OSError, ValueError, TypeError, KeyError) as error:
            raise ValueError(f"{path}: {error}") from error


def text_producer(source):
    return f"{source['target']} / {', '.join(source['cpu'])} / {source['revision'][:12]}"
