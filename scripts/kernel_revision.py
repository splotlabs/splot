# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Build exact kernel revisions and record local comparison reports."""

import argparse
from contextlib import contextmanager
from datetime import datetime, timezone
import fcntl
import getpass
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import tomllib

from kernel_provenance import dump, file_digest, load
from kernel_records import source_name
from kernel_selection import moved_suite, resolve_exact, suite_owns_case


SCHEMA = 1
REPORT_MARKER = ".splot-kernel-report-v1"
REPORT_FILES = {"metadata.json", "raw.jsonl", "summary.md", "replay.txt", "diagnostics.log"}
BACKENDS = ("auto", "sse2", "avx2", "avx512", "neon")
BUILD_ENV = re.compile(
    r"^(?:RUST(?:C.*|FLAGS|UP_TOOLCHAIN|_MIN_STACK)|CARGO_.*|(?:CC|CXX|AR|LD|"
    r"CFLAGS|CXXFLAGS|LDFLAGS)(?:_.*)?|SDKROOT|MACOSX_DEPLOYMENT_TARGET)$"
)
BUILD_SECRETS = re.compile(r"TOKEN|SECRET|PASSWORD|CREDENTIAL|PROXY", re.IGNORECASE)


def command(args, cwd, *, env=None, data=None, check=True):
    pending = waiting = False

    def interrupt(*_):
        nonlocal pending, waiting
        pending = True
        if waiting:
            waiting = False
            raise KeyboardInterrupt

    previous = {}
    try:
        # Defer interruption until Popen transfers ownership of the process group.
        for signum in (signal.SIGINT, signal.SIGTERM):
            if signal.getsignal(signum) != signal.SIG_IGN:
                previous[signum] = signal.signal(signum, interrupt)
        with subprocess.Popen(
            args, cwd=cwd, env=env, stdin=subprocess.PIPE if data is not None else None,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
        ) as process:
            try:
                waiting = True
                if pending:
                    raise KeyboardInterrupt
                stdout, stderr = process.communicate(data)
                waiting = False
            except BaseException:
                waiting = False
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait()
                raise
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)
    if pending:
        raise KeyboardInterrupt
    if check and process.returncode:
        raise subprocess.CalledProcessError(process.returncode, args, stdout, stderr)
    return process.returncode, stdout, stderr


def git(root, *args, data=None):
    env = {key: value for key, value in os.environ.items() if key not in {
        "GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_PREFIX",
    }}
    return command(
        ["git", "-c", "core.hooksPath=/dev/null", *args], root, env=env, data=data,
    )[1]


def resolve(root, revision):
    return git(root, "rev-parse", "--verify", "--end-of-options", revision + "^{commit}").decode().strip()


def digest(value):
    return hashlib.sha256(value).hexdigest()


def write_json(path, value):
    path.write_text(dump(value) + "\n", encoding="utf-8")


class Portable:
    def __init__(self, root, cache, out, temporary):
        self.paths = {
            str(Path.home()): "$HOME", str(root): "$REPO", str(cache): "$CACHE",
            str(out): "$OUT", str(temporary): "$BUILD",
        }
        hostname = socket.gethostname()
        self.private = {getpass.getuser(), hostname, hostname.split(".")[0]}
        for key in ("USER", "LOGNAME", "USERNAME", "HOSTNAME", "COMPUTERNAME"):
            if value := os.environ.get(key):
                self.private.add(value)

    def path_text(self, value):
        for path, replacement in sorted(self.paths.items(), key=lambda item: -len(item[0])):
            value = value.replace(path, replacement)
        value = re.sub(r"/(?:Users|home)/[^/\s'\"]+", "$HOME", value)
        return re.sub(r"(://)[^/\s]+@", r"\1", value)

    def text(self, value):
        value = self.path_text(value)
        for private in sorted(self.private - {""}, key=lambda item: -len(item)):
            value = re.sub(rf"(?<![\w-]){re.escape(private)}(?![\w-])", "<redacted>", value)
        return value

    def value(self, value, redact=None):
        if isinstance(value, dict):
            result = {}
            for key, item in value.items():
                if key in {"contract", "workloads", "measurement"}:
                    result[key] = item
                    continue
                transform = redact
                if key in {"diagnostic", "diagnostics", "reason", "reasons", "warnings",
                           "counter_reason", "executable", "topology_source"}:
                    transform = self.text
                elif key in {"raw", "environment", "codegen_flags", "dependency_features",
                             "command", "build_plan"}:
                    transform = self.path_text
                result[key] = self.value(item, transform)
            return result
        if isinstance(value, list):
            return [self.value(item, redact) for item in value]
        if isinstance(value, str) and redact:
            return redact(value)
        return value


def checkout(root, destination, revision):
    # The clone borrows objects and has its own index, refs, and working files.
    git(root, "clone", "--shared", "--no-checkout", "--quiet", "--", str(root), str(destination))
    git(destination, "checkout", "--detach", "--quiet", revision)


def previous_report(directory):
    marker = directory / REPORT_MARKER
    if marker.is_dir() and not marker.is_symlink():
        return True
    metadata_path, raw_path = directory / "metadata.json", directory / "raw.jsonl"
    try:
        if not all(stat.S_ISREG(path.lstat().st_mode) for path in (metadata_path, raw_path)):
            return False
        metadata = load(metadata_path.read_bytes())
        return (metadata["version"] == SCHEMA and "started_at" in metadata
                and metadata["raw_sha256"] == file_digest(raw_path))
    except (OSError, ValueError, TypeError, KeyError):
        return False


def check_snapshot_links(snapshot):
    metadata = snapshot / ".git"
    for folder, subdirs, files in os.walk(snapshot):
        if Path(folder) == snapshot and ".git" in subdirs:
            subdirs.remove(".git")
        for name in (*subdirs, *files):
            link = Path(folder) / name
            if not link.is_symlink():
                continue
            relative = Path(os.readlink(link))
            if relative.is_absolute() or not Path(os.path.abspath(link.parent / relative)).is_relative_to(snapshot):
                raise ValueError(f"Link {link.relative_to(snapshot)} must stay inside the snapshot.")
            try:
                target = link.resolve(strict=True)
            except (OSError, RuntimeError):
                target = None
            if target is None or not target.is_relative_to(snapshot) or target.is_relative_to(metadata):
                raise ValueError(f"Link {link.relative_to(snapshot)} must point to a file or directory in the snapshot.")


def dirty_snapshot(root, destination, out, excluded_reports):
    if resolve(root, "HEAD") != resolve(destination, "HEAD"):
        raise ValueError("HEAD changed before the snapshot. Repeat the command.")
    for entry in git(root, "ls-files", "-v", "-z", "--cached").split(b"\0"):
        tag, _, name = entry.partition(b" ")
        if tag == b"s":
            flags = "assume-unchanged and skip-worktree"
        elif tag == b"S":
            flags = "skip-worktree"
        elif tag.islower():
            flags = "assume-unchanged"
        else:
            continue
        raise ValueError(f"Clear {flags} for {os.fsdecode(name)} before you use --dirty.")
    patch = git(root, "diff", "--binary", "--full-index", "--no-ext-diff", "--no-textconv", "HEAD")
    if patch:
        git(destination, "apply", "--binary", "--whitespace=nowarn", data=patch)
    untracked = git(root, "ls-files", "-z", "--others", "--exclude-standard").split(b"\0")
    manifest, reports = [], {}
    for name in filter(None, untracked):
        path = Path(os.fsdecode(name))
        source = root / path
        if source.is_relative_to(out):
            continue
        if source.name in REPORT_FILES:
            if source.parent not in reports:
                reports[source.parent] = previous_report(source.parent)
            if reports[source.parent]:
                excluded_reports.append(path)
                continue
        mode = source.lstat().st_mode
        if not (stat.S_ISREG(mode) or stat.S_ISLNK(mode)):
            raise ValueError(f"The snapshot cannot copy {path}. Use a regular file or symbolic link.")
        target = destination / path
        if not target.parent.resolve().is_relative_to(destination):
            raise ValueError(f"The parent of {path} is outside the snapshot.")
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, target, follow_symlinks=False)
        sha = digest(os.fsencode(os.readlink(target))) if stat.S_ISLNK(mode) else file_digest(target)
        manifest.append([os.fsdecode(name), stat.S_IFMT(mode) | (mode & 0o111), sha])
    if not patch and not manifest:
        raise ValueError("The checkout is clean. Omit --dirty.")
    if resolve(root, "HEAD") != resolve(destination, "HEAD"):
        raise ValueError("HEAD changed during the snapshot. Repeat the command.")
    check_snapshot_links(destination)
    return digest(dump([digest(patch), manifest]).encode())


def preflight(args, root):
    if sys.platform == "linux":
        from kernel_linux import preflight as linux_preflight

        return linux_preflight(args.core_class, args.cpu)
    if sys.platform == "darwin":
        from kernel_macos import preflight as macos_preflight

        return macos_preflight({}, cwd=root)
    raise ValueError("This platform does not have a native preflight.")


def config_hashes(root):
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    directories = [cargo_home, *(path / ".cargo" for path in (*reversed(root.parents), root))]
    return [sha for directory in directories for sha in config_hashes_in(directory)]


def config_hashes_in(directory):
    return [file_digest(path) for name in ("config", "config.toml") if (path := directory / name).is_file()]


def actual_rustc(log, suite, host):
    invocations = []
    for line in log.splitlines():
        # Cargo prints a quoted rustc invocation only when it compiles the target.
        if not (match := re.search(r"^\s*Running `(.*)`$", line)):
            continue
        argv = shlex.split(match[1])
        if "--crate-name" not in argv or "--test" not in argv:
            continue
        if argv[argv.index("--crate-name") + 1] == suite:
            invocations.append(argv)
    if len(invocations) != 1:
        raise ValueError("Cargo did not report one compiler invocation for the selected suite.")
    argv = invocations[0]
    target = argv[argv.index("--target") + 1] if "--target" in argv else host
    if target != host:
        raise ValueError("The compiler target differs from the native host.")
    flags = []
    for index, value in enumerate(argv):
        match = re.fullmatch(r"(-C|-Z|--codegen=)(.*)", value)
        if value == "--codegen":
            flag = argv[index + 1]
        elif match:
            flag = match[2] or argv[index + 1]
        else:
            continue
        if not flag.startswith(("metadata=", "extra-filename=", "incremental=")):
            flags.append(flag)
    return target, flags


def cache_context(source, argv, revision, fingerprint):
    rustc = command([os.environ.get("RUSTC", "rustc"), "-Vv"], source)[1].decode().strip()
    cargo = command(["cargo", "-Vv"], source)[1].decode().strip()
    profile = tomllib.loads((source / "Cargo.toml").read_text())["profile"]["release"]
    configuration = config_hashes(source)
    build_env = {key: value for key, value in os.environ.items() if BUILD_ENV.match(key)}
    if any(key.startswith("CARGO_PROFILE_RELEASE_") for key in build_env):
        raise ValueError("Remove Cargo release profile overrides before a kernel comparison.")
    metadata = {
        "revision": revision, "working_tree_sha256": fingerprint, "command": argv,
        "rustc": rustc, "cargo": cargo, "profile": "release", "profile_settings": profile,
        "config_sha256": configuration, "lock_sha256": file_digest(source / "Cargo.lock"),
        "environment": {key: value for key, value in build_env.items() if not BUILD_SECRETS.search(key)},
    }
    key = digest(dump([SCHEMA, metadata, build_env, os.environ.get("PATH")]).encode())
    reusable = len(configuration) == len(config_hashes_in(source / ".cargo"))
    reusable &= not any(
        name.startswith(("RUSTC", "RUSTFLAGS", "CC", "CXX", "AR", "LD", "CFLAGS", "CXXFLAGS",
                         "CARGO_ENCODED_RUSTFLAGS", "CARGO_SOURCE_", "CARGO_PATCH_"))
        or name.endswith(("_LINKER", "_RUNNER"))
        for name in build_env
    )
    return key, metadata, reusable


def read_cache(entry, source_key):
    try:
        record = load((entry / "build.json").read_text())
        if (
            record["key"] == source_key
            and "dependency_features" in record
            and record["binary_sha256"] == file_digest(entry / "artifact")
            and os.access(entry / "artifact", os.X_OK)
        ):
            return record
    except (OSError, KeyError, TypeError, ValueError):
        pass
    return None


def build_suite(source, suite, test, argv, revision, fingerprint, cache, temporary, diagnostics,
                portable, executables):
    key, provenance, reusable = cache_context(source, argv, revision, fingerprint)
    entry = (cache if reusable else temporary) / key
    record = read_cache(entry, key) if reusable else None
    if record is None:
        # Change only the target directory. Cargo still resolves the repo config.
        target = temporary / (source.name + "-" + suite + "-target")
        build_argv = [*argv, "--target-dir", str(target)]
        status, output, log = command(build_argv, source, check=False)
        log = log.decode(errors="replace")
        for line in log.splitlines():
            if line.lstrip().startswith(("error:", "warning:", "Caused by:", "failed to ")):
                diagnostics.write(portable.text(line) + "\n")
        if status:
            raise ValueError(f"Cargo returned status {status}. See diagnostics.log.")
        cargo_records = [load(line) for line in output.split(b"\n") if line.startswith(b"{")]
        for row in cargo_records:
            if row.get("reason") == "compiler-message":
                diagnostics.write(portable.text(row["message"].get("rendered") or ""))
        artifacts = "\n".join(dump(row) for row in cargo_records if row.get("reason") == "compiler-artifact")
        artifact = Path(executables(artifacts, {suite: test})[suite])
        host = next(line.removeprefix("host: ") for line in provenance["rustc"].splitlines()
                    if line.startswith("host: "))
        target_triple, flags = actual_rustc(log, suite, host)
        features = next(row["features"] for row in cargo_records if row.get("executable") == str(artifact))
        dependency_features = {}
        for row in cargo_records:
            if row.get("reason") != "compiler-artifact" or row["profile"]["test"]:
                continue
            package = row["package_id"].replace(source.as_uri(), "$SOURCE")
            groups = dependency_features.setdefault(package, set())
            groups.add(tuple(sorted(row["features"])))
        entry.mkdir(exist_ok=True, mode=0o700)
        with tempfile.TemporaryDirectory(dir=entry) as staging:
            staging = Path(staging)
            shutil.copy2(artifact, staging / "artifact")
            record = {
                "key": key, "binary_sha256": file_digest(staging / "artifact"),
                "target": target_triple, "codegen_flags": flags, "features": sorted(features),
                "dependency_features": [[name, sorted(map(list, groups))]
                                        for name, groups in sorted(dependency_features.items())],
                "command": portable.value(build_argv, portable.path_text),
            }
            write_json(staging / "build.json", record)
            os.replace(staging / "artifact", entry / "artifact")
            os.replace(staging / "build.json", entry / "build.json")
    return entry / "artifact", {**provenance, **record}


def check_builds(before, after, before_suite=None, after_suite=None):
    for name in ("rustc", "cargo", "profile", "profile_settings", "config_sha256", "lock_sha256",
                 "environment", "target", "codegen_flags", "features"):
        if before[name] != after[name]:
            raise ValueError(f"The builds differ in {name}. Use comparable build inputs.")
    dependencies = [build.get("dependency_features") for build in (before, after)]
    if dependencies[0] != dependencies[1] and {before_suite, after_suite} == {
        "recon_filter_kernels", "splot_recon"
    } and all(entries is not None for entries in dependencies):
        # The integration test links the regular library. The library test already records
        # those selected features above, so only that exact dependency entry can differ.
        side = 0 if before_suite == "recon_filter_kernels" else 1
        features = [before["features"]]
        dependencies[side] = [
            [package, variants] for package, variants in dependencies[side]
            if not (package.startswith("path+$SOURCE/crates/splot-recon#") and variants == features)
        ]
    if dependencies[0] != dependencies[1]:
        raise ValueError("The builds differ in dependency features. Use comparable build inputs.")


@contextmanager
def locked_cache(cache):
    cache.mkdir(parents=True, exist_ok=True, mode=0o700)
    with (cache / "session.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def report_table(rows):
    lines = [
        "| Workload | Unit | Before | After | Change | Paired range | A/A range | Result |",
        "| --- | --- | ---: | ---: | ---: | --- | --- | --- |",
    ]

    def interval(bounds):
        return f"{bounds[0]:+.2f}% to {bounds[1]:+.2f}%" if bounds else "—"

    reasons = []
    for row in rows:
        lines.append(
            f"| {row['case']} | {row['unit']} | {row['before']:.4g} | {row['after']:.4g} | "
            f"{row['change_pct']:+.2f}% | {interval(row['range_pct'])} | "
            f"{interval(row['aa_range_pct'])} | {row['verdict']} |"
        )
        if row.get("reason"):
            reasons.append(row["reason"])
    if reasons:
        lines.extend(["", *dict.fromkeys(reasons)])
    for row in rows:
        if "before_mpx_s" in row:
            lines.extend(["", f"Throughput for `{row['case']}` is "
                          f"{row['before_mpx_s']:.3g} to {row['after_mpx_s']:.3g} Mpx/s."])
        elif row["unit"] in ("ns/call", "CPU ns/call"):
            for work in ("pixel", "block", "sample", "coefficient"):
                if f"before_per_{work}" in row:
                    unit = row["unit"].replace("call", work)
                    lines.extend(["", f"Time per {work} is {row[f'before_per_{work}']:.3g} to "
                                  f"{row[f'after_per_{work}']:.3g} {unit}."])
                    break
        if hardware := row.get("hardware"):
            lines.extend(["", f"Hardware counters **{hardware['status']}**."])
            lines.extend(hardware.get("reasons", []))
            for metric, label in (("cycles_per_call", "cycles/call"),
                                  ("instructions_per_call", "instructions/call"), ("ipc", "IPC")):
                if sample := hardware.get(metric):
                    lines.append(f"- {label} {sample['before']:.4g} to {sample['after']:.4g} "
                                 f"({sample['change_pct']:+.2f}%, {sample['verdict']}).")
    return "\n".join(lines)


def summary(metadata, rows):
    lines = ["# Kernel comparison", "", f"Status **{metadata['status']}**."]
    if metadata.get("legacy"):
        lines.append("Legacy fixture. The binary does not attest to the workload or execution path.")
    if metadata.get("reason"):
        lines.extend(["", metadata["reason"]])
    if rows:
        lines.extend(["", report_table(rows), ""])
        for side in ("before", "after"):
            build = metadata["builds"][side]
            line = (f"- {side.title()} `{build['revision'][:12]}`, binary `{build['binary_sha256'][:12]}`, "
                    f"`{build['target']}` release")
            if workload := metadata["workloads"][side]:
                line += (f", `{workload['selector']}`, `{workload['implementation']}` "
                         f"({workload['requested_policy']} → {workload['resolved_backend']})")
                if workload["suite"] != metadata["measurement"]["suite"]:
                    line += f", suite `{workload['suite']}`"
                if "implementation_kind" in workload:
                    line += f", source {source_name(workload)}"
                if workload["production_dispatch"]:
                    line += ", production dispatch"
            lines.append(line + ".")
        if workload := metadata["workloads"]["before"]:
            seed = workload["descriptor"].get("seed", "unavailable")
            lines.append(f"- Fixture parity passed. Seed `{seed}`. Input `{workload['input_fingerprint']}`.")
        host = metadata["host"]
        platform_data = metadata.get("platform", {})
        linux, macos = platform_data.get("linux", {}), platform_data.get("macos", {})
        cpu = macos.get("chip") or ", ".join(linux.get("cpu_model", [])) or host["arch"]
        placement = linux.get("placement", {})
        policy = macos.get("placement") or placement.get("status", "unavailable")
        if placement.get("cpu") is not None:
            policy = f"{placement['core_class'].upper()} core, CPU {placement['cpu']}"
        power = macos.get("power_source")
        if power is None and linux.get("power"):
            power = linux["power"].get("frequency", {}).get("scaling_governor")
        power_mode = macos.get("power_mode")
        if power_mode is not None:
            power = f"{power or 'source unavailable'}, mode {power_mode}"
        system = (f"macOS {macos['os_version']}" if macos.get("os_version")
                  else f"{host['os']} {host['release']}")
        lines.append(f"- {system} on {cpu}. Placement {policy}. "
                     f"Power context {power or 'unavailable'}.")
        lines.append("- Whole-decode status **unmeasured here**.")
    lines.extend(["", "See `metadata.json` for provenance and `replay.txt` for the replay command.", ""])
    return "\n".join(lines)


def selected_workloads(metadata, records):
    options = metadata["measurement"]
    work = {}
    for side in ("before", "after"):
        selector = options[side + "_case"]
        matching = [item for item in records if item["side"] == side and item["selector"] == selector]
        if not matching:
            raise ValueError(f"No {side} records match the exact case {selector!r}.")
        work[side] = matching[0]["contract"]
    return work


def validated_rows(metadata, raw):
    if digest(raw) != metadata["raw_sha256"]:
        raise ValueError("Raw records do not match the report digest.")
    records = [load(line) for line in raw.splitlines()]
    if metadata["status"] in ("failed", "interrupted"):
        return []
    from kernel_macos import METHOD as MACOS_METHOD
    from kernel_records import confirms_policy, validate_identity
    from kernel_stats import CPU_UNIT, SOFTWARE_UNIT, WALL_UNIT, comparable, same_implementation, summarize

    options = metadata["measurement"]
    legacy = metadata["legacy"]
    if type(legacy) is not bool or type(options["control"]) is not bool:
        raise ValueError("Invalid report mode or control setting.")
    before, after = metadata["builds"]["before"], metadata["builds"]["after"]
    for side, build in (("before", before), ("after", after)):
        sha = metadata["revisions"][side]
        if (not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", sha)
                or build["revision"] != sha or not re.fullmatch(r"[0-9a-f]{64}", build["binary_sha256"])
                or build["profile"] != "release"):
            raise ValueError(f"Invalid release build provenance for {side}.")
    workloads = selected_workloads(metadata, records)
    if workloads != metadata["workloads"]:
        raise ValueError("The recorded workloads differ from the selected workloads.")
    if any((workload is None) != legacy for workload in workloads.values()):
        raise ValueError("The fixture contract differs from the report mode.")
    a, b = workloads["before"], workloads["after"]
    if not legacy:
        validate_identity(a, require_parity=True)
        validate_identity(b, require_parity=True)
        comparable(a, b)
    check_builds(before, after, before.get("suite") if legacy else a["suite"],
                 after.get("suite") if legacy else b["suite"])
    same = (not legacy and before["binary_sha256"] == after["binary_sha256"]
            and same_implementation(a, b))
    # Identical copies across backends can also carry a consistent false flag.
    prior_copy = (same and a["resolved_backend"] != b["resolved_backend"]
                  and records[0]["same_implementation"] is False)
    recorded_same = same and not prior_copy
    unit = SOFTWARE_UNIT if options["instructions"] else CPU_UNIT if options["cpu_time"] else WALL_UNIT
    hardware = options["perf_stat"] or options["macos_counters"]
    if options["perf_stat"] and options["macos_counters"]:
        raise ValueError("Select one hardware counter provider.")
    for record in records:
        side = "before" if record["side"] == "control" else record["side"]
        if (record["unit"] != unit or record["selector"] != options[side + "_case"]
                or record["contract"] != workloads[side] or record["same_implementation"] is not recorded_same
                or ("hardware" in record) != hardware):
            raise ValueError("Observation identity differs from report provenance.")
        if hardware:
            capture = record["hardware"]
            for name in ("N", "2N"):
                if name not in capture:
                    continue
                sample = capture[name]
                if not isinstance(sample, dict):
                    raise ValueError("Invalid saved counter totals.")
                method = sample.get("method")
                if options["macos_counters"]:
                    matches = method == MACOS_METHOD
                else:
                    matches = method is None and ("pmu" in sample or sample.get("status") == "unavailable")
                if not matches:
                    raise ValueError("The saved counter provider differs from the selected option.")
        if workload := workloads[side]:
            if (not suite_owns_case(options["suite"], workload)
                    or metadata["builds"][side].get("suite", workload["suite"]) != workload["suite"]
                    or not confirms_policy(workload, options[side + "_backend"] or "auto")):
                raise ValueError("The fixture suite or policy differs from the selected options.")
    if prior_copy:
        for record in records:
            record["same_implementation"] = True
    return summarize(records, options["control"], options["pairs"], options["repeats"])


def load_report(path):
    metadata = load((path / "metadata.json").read_text())
    if not isinstance(metadata, dict) or type(metadata.get("version")) is not int or metadata["version"] != SCHEMA:
        raise ValueError("Report schema version is unsupported.")
    if metadata.get("status") not in ("complete", "failed", "interrupted"):
        raise ValueError("Report status is invalid.")
    rows = validated_rows(metadata, (path / "raw.jsonl").read_bytes())
    return metadata, rows


def review(paths):
    reports = [load_report(path) for path in paths]
    if len(reports) == 1:
        print(summary(*reports[0]), end="")
        return
    (first, rows_a), (second, rows_b) = reports
    if not rows_a or not rows_b or first["legacy"] or second["legacy"]:
        raise ValueError("Historical review requires two completed reports with contract records.")
    def host_identity(metadata):
        platform = metadata.get("platform", {})
        linux, macos = platform.get("linux", {}), platform.get("macos", {})
        return (
            metadata["host"],
            [linux.get(key) for key in ("cpu_model", "available_features", "allowed_cpus",
                                        "online_cpus", "placement")],
            [macos.get(key) for key in ("hardware_model", "chip", "os_build", "host_features",
                                        "qos_policy", "launcher_nice", "power_source", "power_mode")],
        )

    def workload_identity(metadata):
        return [
            tuple(metadata["workloads"][side][key] for key in
                  ("suite", "selector", "workload_id", "input_fingerprint", "descriptor", "requested_policy"))
            for side in ("before", "after")
        ]

    if (
        host_identity(first) != host_identity(second)
        or first["measurement"] != second["measurement"]
        or workload_identity(first) != workload_identity(second)
    ):
        raise ValueError("Report machine, measurement options, or workload identity differs.")
    for side in ("before", "after"):
        check_builds(first["builds"][side], second["builds"][side])
    print("# Historical kernel comparison\n")
    print("The tables describe independent sessions. Each paired change applies to its session.\n")
    for metadata, rows in reports:
        print(f"## Session {metadata['started_at']}\n")
        print(report_table(rows))
        print("\n```json")
        print(json.dumps(metadata, indent=2, allow_nan=False, sort_keys=True))
        print("```\n")


def arguments(suites, argv):
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    compare = modes.add_parser("compare", help="compare two revisions or two exact cases")
    compare.add_argument("--suite", choices=suites, required=True)
    compare.add_argument("--base")
    compare.add_argument("--head", default="HEAD")
    compare.add_argument("--case", help="select one exact label in both binaries")
    compare.add_argument("--before-case")
    compare.add_argument("--after-case")
    compare.add_argument("--dirty", action="store_true", help="test a snapshot of changes to the current HEAD")
    compare.add_argument("--expect-dirty", metavar="SHA256", help="verify the dirty snapshot before the build")
    compare.add_argument("--legacy", action="store_true", help="use a binary without contract records")
    compare.add_argument("--out", type=Path, required=True, help="write the report to a new directory")
    compare.add_argument("--control", action="store_true")
    compare.add_argument("--pairs", type=int, default=6)
    compare.add_argument("--repeats", type=int, default=1)
    compare.add_argument("--calls", type=int, default=2048)
    modeset = compare.add_mutually_exclusive_group()
    modeset.add_argument("--cpu-time", action="store_true")
    modeset.add_argument("--instructions", type=Path, metavar="CLIENT")
    compare.add_argument("--expect-client", metavar="SHA256", help="check the DynamoRIO client before the build")
    hardware = compare.add_mutually_exclusive_group()
    hardware.add_argument("--perf-stat", action="store_true")
    hardware.add_argument("--macos-counters", action="store_true")
    for side in ("before", "after"):
        compare.add_argument(f"--{side}-backend", choices=BACKENDS)
    flags = (compare, modes.add_parser("preflight", help="report available native measurement context"))
    for mode in flags:
        mode.add_argument("--core-class", choices=("p", "e"))
        mode.add_argument("--cpu", type=int)
    review_parser = modes.add_parser("report", help="regenerate a report or review two historical reports")
    review_parser.add_argument("paths", type=Path, nargs="+")
    args = parser.parse_args(argv)
    if args.mode == "report" and len(args.paths) > 2:
        parser.error("Pass one report directory or two report directories.")
    if args.mode == "compare":
        if args.pairs < 2 or args.repeats < 1:
            parser.error("Use at least two pairs and one repeat.")
        if not 1 <= args.calls <= (2**32 - 1) // 2:
            parser.error("Use a call count that permits N and 2N positive u32 calls.")
        if (args.perf_stat or args.macos_counters) and (args.instructions or args.legacy):
            parser.error("Use exact selectors and native timing for optional hardware counters.")
        if args.case and (args.before_case or args.after_case):
            parser.error("Use --case or both --before-case and --after-case.")
        if not args.case and not (args.before_case and args.after_case):
            parser.error("Set --case or both --before-case and --after-case.")
        if args.legacy and not args.case:
            parser.error("Legacy mode requires --case.")
        if args.dirty and not args.base:
            parser.error("Dirty mode requires --base.")
        if args.expect_client and not args.instructions:
            parser.error("--expect-client requires --instructions.")
        if args.expect_dirty and not args.dirty:
            parser.error("--expect-dirty requires --dirty.")
    return args


def options(args, client):
    default_backend = os.environ.get("SPLOT_SIMD") or "auto"
    return {
        "suite": args.suite, "before_case": args.before_case or args.case,
        "after_case": args.after_case or args.case,
        "before_backend": args.before_backend or default_backend,
        "after_backend": args.after_backend or default_backend, "pairs": args.pairs, "repeats": args.repeats,
        "calls": args.calls, "control": args.control, "cpu_time": args.cpu_time,
        "instructions": file_digest(client) if client else None, "cpu": args.cpu,
        "core_class": args.core_class, "perf_stat": args.perf_stat,
        "macos_counters": args.macos_counters,
    }


def comparison_flags(args):
    flags = ["--pairs", str(args.pairs), "--repeats", str(args.repeats), "--calls", str(args.calls)]
    for name in ("control", "cpu_time", "legacy", "perf_stat", "macos_counters"):
        if getattr(args, name):
            flags.append("--" + name.replace("_", "-"))
    for name in ("before_backend", "after_backend", "core_class", "cpu"):
        value = getattr(args, name)
        if name.endswith("_backend") and value is None:
            value = os.environ.get("SPLOT_SIMD") or "auto"
        if value is not None:
            flags.extend(["--" + name.replace("_", "-"), str(value)])
    if args.legacy:
        flags.extend(["--case", args.case])
    else:
        flags.extend(["--before-case", args.before_case or args.case,
                      "--after-case", args.after_case or args.case])
    return flags


def compare(args, root, test, build_command, executables, discover_suite=None):
    cache = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "splot/kernel-suite"
    cache = cache.resolve()
    temporary_parent = Path(tempfile.gettempdir()).resolve()
    checkout_root = root.resolve()
    for variable, directory in (("XDG_CACHE_HOME", cache), ("TMPDIR", temporary_parent)):
        if directory.is_relative_to(checkout_root):
            raise ValueError(f"Set {variable} to a directory outside the source checkout for kernel-suite.py compare.")
    out = args.out.resolve()
    out.mkdir(parents=True, mode=0o700)
    # An empty directory marks the report before the first file can reach the source snapshot.
    (out / REPORT_MARKER).mkdir()
    metadata = {
        "version": SCHEMA, "started_at": datetime.now(timezone.utc).isoformat(),
        "status": "failed", "legacy": args.legacy, "builds": {},
    }
    rows = []
    replay = "Resolve the setup error before you repeat the command.\n"
    raw = b""
    with tempfile.TemporaryDirectory(prefix="splot-kernel-", dir=temporary_parent) as directory, \
            (out / "diagnostics.log").open("w", encoding="utf-8") as diagnostics:
        temporary = Path(directory)
        temporary_raw = temporary / "raw.jsonl"
        portable = Portable(root, cache, out, temporary)
        stage = "setup"
        try:
            client = None
            if args.instructions:
                client_dir = temporary / "dynamorio-client"
                client_dir.mkdir()
                client = client_dir / args.instructions.name
                shutil.copyfile(args.instructions, client)
            metadata["measurement"] = options(args, client)
            client_digest = metadata["measurement"]["instructions"]
            if args.expect_client and client_digest != args.expect_client:
                raise ValueError("The DynamoRIO client does not match --expect-client.")
            uname = os.uname()
            metadata["host"] = {"os": uname.sysname, "release": uname.release, "arch": uname.machine}
            head = resolve(root, args.head)
            base = resolve(root, args.base) if args.base else head
            if args.dirty and head != resolve(root, "HEAD"):
                raise ValueError("Dirty mode requires the current HEAD as the candidate.")
            if not args.base and args.head != "HEAD":
                raise ValueError("Set --base when you specify --head.")
            flags = comparison_flags(args)
            replay_flags = flags.copy()
            if client:
                flags.extend(["--instructions", str(client)])
                original = args.instructions.absolute()
                replay_path = "PATH_TO_DYNAMORIO_CLIENT"
                if original.is_relative_to(checkout_root):
                    relative = original.relative_to(checkout_root)
                    if ".." not in relative.parts and portable.text(str(relative)) == str(relative):
                        replay_path = str(relative)
                replay_flags.extend(["--instructions", replay_path, "--expect-client", client_digest])
            replay = shlex.join([
                "python3", "scripts/kernel-suite.py", "compare", "--suite", args.suite,
                "--out", "kernel-replay", "--base", base, "--head", head,
                *(["--dirty"] if args.dirty else []), *replay_flags,
            ]) + "\n"
            metadata["revisions"] = {"before": base, "after": head}
            argv = [*build_command("release", {args.suite: test}), "-vv"]
            metadata["build_plan"] = argv
            binaries, routes, builds = {}, {}, {}
            with locked_cache(cache):
                for side, revision in (("before", base), ("after", head)):
                    stage = f"{side} build"
                    dirty = side == "after" and args.dirty
                    same_checkout = side == "after" and revision == base and not dirty
                    source = temporary / ("before" if same_checkout else side)
                    if not same_checkout:
                        checkout(root, source, revision)
                    fingerprint = None
                    if dirty:
                        excluded = []
                        try:
                            fingerprint = dirty_snapshot(root, source, out, excluded)
                        finally:
                            for path in excluded:
                                diagnostics.write(portable.text(f"Excluded reserved report file {path}.\n"))
                        if args.expect_dirty and args.expect_dirty != fingerprint:
                            raise ValueError("The dirty snapshot does not match --expect-dirty.")
                        replay = replay.rstrip() + " --expect-dirty " + fingerprint + "\n"
                    elif not same_checkout:
                        check_snapshot_links(source)

                    def build(target):
                        target_test = test if target == args.suite else "kernel_timing_"
                        key = source, target
                        if key not in builds:
                            target_argv = [*build_command("release", {target: target_test}), "-vv"]
                            builds[key] = build_suite(
                                source, target, target_test, target_argv, revision, fingerprint, cache,
                                temporary, diagnostics, portable, executables,
                            )
                        return builds[key]

                    route = args.suite, test
                    selector = metadata["measurement"][side + "_case"]
                    if discover_suite and moved_suite(args.suite, selector):
                        env = {key: value for key, value in os.environ.items() if not key.startswith("SPLOT_KERNEL")}
                        env.update(SPLOT_KERNEL=selector, SPLOT_KERNEL_EXACT="1", SPLOT_KERNEL_JSON="2")
                        env.setdefault("RUST_MIN_STACK", "16777216")
                        if backend := metadata["measurement"][side + "_backend"]:
                            env["SPLOT_SIMD"] = backend

                        def discover(target):
                            binary, _ = build(target)
                            target_test = test if target == args.suite else "kernel_timing_"
                            return discover_suite(str(binary), target, target_test, env, source, "list")

                        case = resolve_exact(args.suite, selector, discover, verify=not args.legacy)
                        if not args.legacy:
                            if case is None:
                                raise ValueError(f"No kernel labels matched {selector!r}.")
                            if not (case["descriptor"] or {}).get("parity"):
                                raise ValueError(f"{selector} lacks a verified workload. Use --legacy for legacy timing.")
                        if case is not None:
                            route = case["suite"], case["test"]

                    routes[side] = route
                    binaries[side], provenance = build(route[0])
                    metadata["builds"][side] = {**provenance, "suite": route[0]}
                stage = "build compatibility"
                check_builds(metadata["builds"]["before"], metadata["builds"]["after"],
                             routes["before"][0], routes["after"][0])
                stage = "comparison"
                host_report = temporary / "host.json"
                status, result, log = command([
                    sys.executable, str(root / "scripts/compare-kernels.py"),
                    str(binaries["before"]), str(binaries["after"]), "--test", routes["before"][1],
                    "--suite", routes["before"][0],
                    *(["--after-test", routes["after"][1]] if routes["after"][1] != routes["before"][1] else []),
                    *(["--after-suite", routes["after"][0]] if routes["after"][0] != routes["before"][0] else []),
                    "--raw-file", str(temporary_raw),
                    "--host-file", str(host_report), *flags,
                    *(["--legacy-exact"] if args.legacy else []),
                ], root, check=False)
                diagnostics.write(portable.text(log.decode(errors="replace")))
                diagnostics.write(portable.text(result.decode(errors="replace")))
                if host_report.is_file() and host_report.stat().st_size:
                    metadata["platform"] = load(host_report.read_text())
                if status:
                    raise ValueError(f"The comparison process returned status {status}. See diagnostics.log.")
            stage = "report validation"
            records = [load(line) for line in temporary_raw.read_bytes().splitlines()]
            metadata["workloads"] = selected_workloads(metadata, records)
            raw = "".join(dump(portable.value(record)) + "\n" for record in records).encode()
            rows = validated_rows(portable.value({
                **metadata, "status": "complete", "raw_sha256": digest(raw),
            }), raw)
            metadata["status"] = "complete"
        except KeyboardInterrupt:
            metadata.update(status="interrupted", reason=f"Interrupted during {stage}.")
        except subprocess.CalledProcessError as error:
            diagnostics.write(portable.text((error.stderr or b"").decode(errors="replace")))
            metadata["reason"] = f"The {stage} command failed. See diagnostics.log."
        except StopIteration:
            metadata["reason"] = f"The {stage} did not return the required record."
        except (OSError, ValueError, KeyError, TypeError, SystemExit) as error:
            metadata["reason"] = f"The {stage} failed. {error}"
        finally:
            if metadata["status"] != "complete" and temporary_raw.is_file():
                rows, raw_parts = [], []
                for line in temporary_raw.read_bytes().splitlines():
                    try:
                        record = load(line)
                        if not isinstance(record, dict):
                            raise ValueError("An observation must be a JSON object.")
                        raw_parts.append(dump(portable.value(record)) + "\n")
                    except ValueError:
                        diagnostics.write("The raw records contained an invalid JSON line.\n")
                raw = "".join(raw_parts).encode()
            metadata = portable.value(metadata)
            metadata["raw_sha256"] = digest(raw)
            (out / "raw.jsonl").write_bytes(raw)
            write_json(out / "metadata.json", metadata)
            (out / "replay.txt").write_text(replay)
            (out / "summary.md").write_text(summary(metadata, rows))
    print(summary(metadata, rows), file=sys.stderr if metadata["status"] != "complete" else sys.stdout)
    return {"complete": 0, "failed": 1, "interrupted": 130}[metadata["status"]]


def main(root, suites, build_command, executables, argv, discover_suite=None):
    args = arguments(suites, argv)

    def interrupted(*_):
        raise KeyboardInterrupt

    previous = signal.getsignal(signal.SIGTERM)
    if previous != signal.SIG_IGN:
        signal.signal(signal.SIGTERM, interrupted)
    try:
        if args.mode == "report":
            review(args.paths)
            return 0
        if args.mode == "preflight":
            native = preflight(args, root)
            print(dump(Portable(root, root, root, root).value(native)))
            placement = native.get("placement")
            return int(isinstance(placement, dict) and placement.get("status") == "unknown")
        return compare(args, root, suites[args.suite], build_command, executables, discover_suite)
    except KeyboardInterrupt:
        return 130
    except (OSError, ValueError, KeyError, TypeError, ImportError) as error:
        print(f"Kernel suite error. {error}", file=sys.stderr)
        return 1
    finally:
        if previous != signal.SIG_IGN:
            signal.signal(signal.SIGTERM, previous)
