# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Save or read native kernel discovery records with build provenance."""

import hashlib
import json
import os
import platform
import re
import subprocess
import sys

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


def producer(root, profile):
    rustc = subprocess.check_output([os.environ.get("RUSTC", "rustc"), "-vV"], cwd=root, text=True).strip()
    match = re.search(r"^host: (\S+)$", rustc, re.MULTILINE)
    arch = platform.machine().lower()
    arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(arch, arch)
    if not match or match[1].split("-", 1)[0] != arch:
        raise ValueError("Use a Rust toolchain for the native CPU architecture.")
    if sys.platform == "linux":
        from kernel_linux import cpu_info

        cpu, _ = cpu_info(set())
    elif sys.platform == "darwin":
        from kernel_macos import sysctl

        if sysctl("sysctl.proc_translated") == "1":
            raise ValueError("Run catalog discovery from a native process.")
        cpu = [sysctl("machdep.cpu.brand_string")]
    else:
        cpu = [platform.processor()]
    if not cpu or not all(cpu):
        raise ValueError("Cannot identify the CPU for this catalog.")
    return {
        "revision": clean_revision(root), "target": match[1], "cpu": cpu,
        "profile": profile, "rustc": rustc,
    }


def snapshot(root, source, binaries, rows):
    if clean_revision(root) != source["revision"]:
        raise ValueError("The source revision changed during discovery. Repeat the command.")
    digests = {}
    for suite, binary in binaries.items():
        with open(binary, "rb") as stream:
            digests[suite] = hashlib.file_digest(stream, "sha256").hexdigest()
    return {"version": 1, "producer": {**source, "binaries": digests}, "cases": rows}


def read_catalogs(paths, suites):
    revision = None
    seen = set()
    for path in paths:
        try:
            if not path.is_file():
                raise ValueError("Use a regular catalog file.")
            catalog = json.loads(path.read_text(encoding="utf-8"))
            source = catalog["producer"]
            if (type(catalog["version"]) is not int or catalog["version"] != 1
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
            if revision is not None and revision != source["revision"]:
                raise ValueError("Use catalogs from the same source revision.")
            revision = source["revision"]
            for row in catalog["cases"]:
                validate_identity(row)
                if row["mode"] != "list" or row["suite"] not in source["binaries"]:
                    raise ValueError("Expected a discovery record with a producer binary.")
                binary = source["binaries"][row["suite"]]
                origin = {key: source[key] for key in ("revision", "target", "cpu", "profile", "rustc")}
                result = {**row, "producer": {**origin, "binary_sha256": binary}}
                identity = json.dumps(result, sort_keys=True, allow_nan=False)
                if identity not in seen:
                    seen.add(identity)
                    yield result
        except (OSError, ValueError, TypeError, KeyError) as error:
            raise ValueError(f"{path}: {error}") from error


def text_producer(source):
    return f"{source['target']} / {', '.join(source['cpu'])} / {source['revision'][:12]}"
