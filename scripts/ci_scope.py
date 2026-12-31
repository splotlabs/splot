# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Compute affected CI jobs and matrices for a pull request from the Cargo crate DAG."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tomllib

GENERIC_X86_CLIPPY = {
    "variant": "0",
    "check": "clippy --workspace --all-targets --all-features --locked -- -D warnings",
}
GENERIC_X86_LIB = {
    "variant": "1",
    "check": "test --locked -p splot-core -p splot-recon -p splot-decode --lib",
}
GENERIC_X86_PARITY = {
    "variant": "2",
    "check": "test --locked -p splot-decode --test simd_backend_parity",
}

FUZZ_GROUP_OF = {
    ("core",): "core,validate",
    ("validate",): "core,validate",
    ("recon",): "recon",
    ("decode",): "decode",
    ("encode",): "encode",
}

FUZZ_GROUP_CRATES = {
    "core,validate": {"splot-tables", "splot-core", "splot-parser", "splot-validate"},
    "recon": {"splot-tables", "splot-core", "splot-recon"},
    "decode": {"splot-decode"},
    "encode": {"splot-encode"},
}

WORKSPACE_TEST_CRATES = {
    "splot-core",
    "splot-parallel",
    "splot-tables",
    "splot-recon",
    "splot-parser",
    "splot-validate",
    "splot-capi",
    "xtask",
}

GLOBAL_EXACT = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "clippy.toml",
        "rustfmt.toml",
        "deny.toml",
        ".github/workflows/ci.yml",
        "scripts/ci_scope.py",
    }
)
GLOBAL_PREFIXES = (".cargo/", ".github/actions/setup-rust/")

# Non-codec files already validated by the always-on `ci` job (fmt/clippy/repo checks/unit tests).
CI_ONLY_EXACT = frozenset(
    {
        "AGENTS.md",
        "CHANGELOG.md",
        "CLAUDE.md",
        "LICENSE.md",
        "README.md",
        "_typos.toml",
        "lefthook.yml",
        ".editorconfig",
        ".gitignore",
        "release-plz.toml",
        ".github/dependabot.yml",
        ".github/copilot-instructions.md",
        ".github/workflows/pr-title.yml",
        ".github/workflows/zizmor.yml",
        ".github/workflows/release-bundle.yml",
        ".github/workflows/release-delivery.yml",
        ".github/workflows/release-pr.yml",
        ".github/workflows/simd-avx512-qualification.yml",
        ".github/workflows/portable-x86.yml",
        "scripts/promote_bd_rate_points.py",
        "scripts/test_promote_bd_rate_points.py",
        "scripts/test_ci_scope.py",
        "scripts/prepare-simd-ewouth.py",
        "scripts/compare-kernels.py",
        "scripts/test_compare_kernels.py",
    }
)
CI_ONLY_PREFIXES = (
    "docs/",
    "tools/",
    "scripts/release/",
    "scripts/spec/",
    "scripts/kernel",
    "scripts/test_kernel",
)


def load_reverse_deps(repo_root: Path) -> tuple[set[str], dict[str, set[str]]]:
    crates: set[str] = set()
    rev: dict[str, set[str]] = {}
    for manifest in sorted((repo_root / "crates").glob("*/Cargo.toml")):
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        name = data["package"]["name"]
        crates.add(name)
        rev.setdefault(name, set())
        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            for dep in data.get(section, {}):
                if dep.startswith("splot-"):
                    rev.setdefault(dep, set()).add(name)
    return crates, rev


def load_fuzz_targets(repo_root: Path) -> tuple[dict[str, list[str]], dict[str, str]]:
    data = tomllib.loads((repo_root / "fuzz/Cargo.toml").read_text(encoding="utf-8"))
    groups: dict[str, list[str]] = {}
    target_to_group: dict[str, str] = {}
    for entry in data["bin"]:
        key = tuple(sorted(entry.get("required-features", [])))
        if key not in FUZZ_GROUP_OF:
            raise ValueError(
                f"fuzz target {entry['name']}: no CI group for required-features {list(key)}"
            )
        group = FUZZ_GROUP_OF[key]
        groups.setdefault(group, []).append(entry["name"])
        target_to_group[entry["name"]] = group
    return groups, target_to_group


def transitive_closure(seeds: set[str], rev: dict[str, set[str]]) -> set[str]:
    affected = set(seeds)
    stack = list(seeds)
    while stack:
        crate = stack.pop()
        for dependent in rev.get(crate, ()):
            if dependent not in affected:
                affected.add(dependent)
                stack.append(dependent)
    return affected


def changed_files_from_git(repo_root: Path) -> list[str] | None:
    verify = subprocess.run(
        ["git", "rev-parse", "--verify", "HEAD^1"],
        cwd=repo_root,
        capture_output=True,
        check=False,
    )
    if verify.returncode != 0:
        return None
    diff = subprocess.run(
        ["git", "diff", "--name-only", "HEAD^1", "HEAD"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if diff.returncode != 0:
        return None
    return [line.strip() for line in diff.stdout.splitlines() if line.strip()]


def build_fuzz_matrices(
    all_groups: dict[str, list[str]], selected_groups: set[str]
) -> tuple[list[dict[str, str]], list[dict[str, str]]]:
    groups = [
        {"features": name, "targets": " ".join(targets)}
        for name, targets in all_groups.items()
        if name in selected_groups
    ]
    pairs = [
        {"features": name, "targets": " ".join(targets[i : i + 4])}
        for name, targets in all_groups.items()
        if name in selected_groups
        for i in range(0, len(targets), 4)
    ]
    return groups, pairs


def compute_scope(
    repo_root: Path,
    event_name: str,
    files: list[str] | None,
    *,
    draft: bool = False,
    head_ref: str = "",
) -> dict[str, object]:
    if event_name == "pull_request" and draft and head_ref.startswith("release-plz-"):
        return {
            "workspace-tests": False,
            "decode": False,
            "cli": False,
            "encode": False,
            "capi": False,
            "coverage": False,
            "clippy-arm": False,
            "arm-suites": [],
            "generic-x86-checks": [],
            "ewouth": False,
            "encoder-avm-clips": False,
            "release-cli": False,
            "perf": False,
            "bd-rate": False,
            "fuzz": False,
            "fuzz-groups": [],
            "fuzz-pairs": [],
            "supply-chain": False,
        }
    all_crates, rev = load_reverse_deps(repo_root)
    fuzz_all, target_to_group = load_fuzz_targets(repo_root)

    run_all = event_name != "pull_request" or not files
    direct_crates: set[str] = set()
    xtask_changed = False
    ewouth_direct = False
    encoder_avm_direct = False
    perf_spec = False
    bd_rate_spec = False
    binary_size_spec = False
    supply_chain = False
    direct_fuzz_groups: set[str] = set()

    if not run_all:
        assert files is not None
        for path in files:
            if path in GLOBAL_EXACT or path.startswith(GLOBAL_PREFIXES):
                run_all = True
                break
            if path in CI_ONLY_EXACT or path.startswith(CI_ONLY_PREFIXES):
                continue
            if path.startswith("crates/"):
                parts = path.split("/")
                crate = parts[1] if len(parts) >= 2 else ""
                if crate not in all_crates:
                    run_all = True
                    break
                direct_crates.add(crate)
                if parts[-1] == "Cargo.toml":
                    supply_chain = True
                continue
            if path.startswith("xtask/"):
                xtask_changed = True
                if path == "xtask/Cargo.toml":
                    supply_chain = True
                if path == "xtask/src/bd_rate.rs":
                    bd_rate_spec = True
                elif path == "xtask/src/binary_size.rs":
                    binary_size_spec = True
                elif path in ("xtask/src/perf.rs", "xtask/src/encode_perf.rs") or path.startswith(
                    "xtask/perf-client/"
                ):
                    perf_spec = True
                elif path == "xtask/src/seed_fuzz_corpus.rs":
                    direct_fuzz_groups.update(fuzz_all.keys())
                continue
            if path.startswith("fuzz/"):
                if path in ("fuzz/Cargo.toml", "fuzz/Cargo.lock"):
                    supply_chain = True
                    direct_fuzz_groups.update(fuzz_all.keys())
                elif path.startswith("fuzz/fuzz_targets/") and path.endswith(".rs"):
                    stem = Path(path).stem
                    group = target_to_group.get(stem)
                    if group:
                        direct_fuzz_groups.add(group)
                    else:
                        direct_fuzz_groups.update(fuzz_all.keys())
                else:
                    direct_fuzz_groups.update(fuzz_all.keys())
                continue
            if path == "tests/conformance/aom-ctc.toml":
                bd_rate_spec = True
                continue
            if path in (
                "tests/conformance/ewouth-av2.toml",
                "scripts/check-external-vectors.py",
                "scripts/test_external_vectors.py",
            ):
                ewouth_direct = True
                continue
            if path == "scripts/check-encoder-avm.py":
                encoder_avm_direct = True
                continue
            if path.startswith("tests/perf/"):
                perf_spec = True
                continue
            if path.startswith("tests/downstream/"):
                continue
            if path.startswith(("tests/conformance/", "tests/fixtures/")):
                direct_crates.update(all_crates)
                xtask_changed = True
                direct_fuzz_groups.update(fuzz_all.keys())
                continue
            # Unknown path: fail open so CI never skips coverage silently.
            run_all = True
            break

    if run_all:
        affected = set(all_crates) | {"xtask"}
        ewouth = True
        encoder_avm_clips = True
        perf = True
        bd_rate = True
        supply_chain = True
        selected_fuzz = set(fuzz_all.keys())
        any_workspace_crate = True
    else:
        affected = transitive_closure(direct_crates, rev)
        if xtask_changed:
            affected.add("xtask")
        any_workspace_crate = bool(affected)
        ewouth = ewouth_direct or "splot-decode" in affected or "splot-cli" in direct_crates
        encoder_avm_clips = (
            encoder_avm_direct or "splot-encode" in affected or "splot-cli" in direct_crates
        )
        perf = perf_spec or "splot-cli" in affected
        bd_rate = bd_rate_spec or "splot-cli" in affected
        selected_fuzz = set(direct_fuzz_groups)
        for group, crates in FUZZ_GROUP_CRATES.items():
            if affected & crates:
                selected_fuzz.add(group)

    arm_suites = []
    if affected & {"splot-recon", "splot-decode"}:
        arm_suites.append("recon-decode")
    if "splot-encode" in affected:
        arm_suites.append("encode-kernels")

    generic_x86 = []
    if any_workspace_crate:
        generic_x86.append(GENERIC_X86_CLIPPY)
    if affected & {"splot-core", "splot-recon", "splot-decode"}:
        generic_x86.append(GENERIC_X86_LIB)
    if "splot-decode" in affected:
        generic_x86.append(GENERIC_X86_PARITY)

    fuzz_groups, fuzz_pairs = build_fuzz_matrices(fuzz_all, selected_fuzz)
    release_cli = (
        "splot-cli" in affected or ewouth or encoder_avm_clips or perf or bd_rate or binary_size_spec
    )

    return {
        "workspace-tests": bool(affected & WORKSPACE_TEST_CRATES),
        "decode": "splot-decode" in affected,
        "cli": "splot-cli" in affected,
        "encode": "splot-encode" in affected,
        "capi": "splot-capi" in affected or binary_size_spec,
        "coverage": bool(affected & {"splot-validate", "splot-tables"}),
        "clippy-arm": any_workspace_crate,
        "arm-suites": arm_suites,
        "generic-x86-checks": generic_x86,
        "ewouth": ewouth,
        "encoder-avm-clips": encoder_avm_clips,
        "release-cli": release_cli,
        "perf": perf,
        "bd-rate": bd_rate,
        "fuzz": bool(fuzz_groups),
        "fuzz-groups": fuzz_groups,
        "fuzz-pairs": fuzz_pairs,
        "supply-chain": supply_chain,
    }


def write_outputs(scope: dict[str, object]) -> None:
    out_path = os.environ.get("GITHUB_OUTPUT")
    lines = []
    for key, value in scope.items():
        if isinstance(value, bool):
            encoded = "true" if value else "false"
        else:
            encoded = json.dumps(value, separators=(",", ":"))
        lines.append(f"{key}={encoded}")
    text = "\n".join(lines) + "\n"
    if out_path:
        with Path(out_path).open("a", encoding="utf-8") as fh:
            fh.write(text)
    sys.stdout.write(text)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event", required=True)
    parser.add_argument("--draft", default="false")
    parser.add_argument("--head-ref", default="")
    args = parser.parse_args()
    repo_root = Path(__file__).resolve().parent.parent
    files = changed_files_from_git(repo_root) if args.event == "pull_request" else None
    scope = compute_scope(
        repo_root,
        args.event,
        files,
        draft=args.draft == "true",
        head_ref=args.head_ref,
    )
    write_outputs(scope)
    return 0


if __name__ == "__main__":
    sys.exit(main())
