# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Derive and validate the architecture kernel inventory from Rust family declarations."""

from pathlib import Path
import re


_AVX2_BYTE_PUT = Path("crates/splot-recon/src/subpel_mc/eight_bit/avx2.rs")
_NEON_BYTE_PUT = Path("crates/splot-recon/src/subpel_mc/eight_bit/neon/dot.rs")
_WIDE_KERNELS = Path("crates/splot-recon/src/wide_kernels.rs")

_X86_POLICY_FEATURES = {
    "fallback": frozenset(),
    "sse2": frozenset({"sse2"}),
    "sse4.2": frozenset({"sse2", "sse4.2"}),
    "avx2": frozenset({"sse2", "sse4.2", "avx2"}),
    "avx512": frozenset({"sse2", "sse4.2", "avx2", "avx512"}),
}
_ARM_POLICY_FEATURES = {
    "fallback": frozenset(),
    "neon": frozenset({"neon", "dotprod", "i8mm"}),
}
_HOST_FEATURE_KEY = {
    "avx512": "avx512f",
}
_NEON_CALLABLE_OP = {
    "subpel.byte.neon": "subpel.byte-put",
    "subpel.paired-put.neon": "subpel.paired-put",
    "subpel.compound-cell.neon": "subpel.compound-cell",
    "subpel.compound-strips.neon": "subpel.compound-strips",
    "subpel.cell-windows.neon": "subpel.cell-windows",
    "subpel.cell-program.neon": "subpel.cell-program",
}


def target_arch(target):
    if not target:
        return None
    arch = target.partition("-")[0].lower()
    if arch in ("arm64", "aarch64"):
        return "aarch64"
    if re.fullmatch(r"x86_64h?", arch):
        return "x86_64"
    if re.fullmatch(r"i[3-6]86", arch):
        return "x86"
    if arch.startswith(("arm", "thumb")):
        return "arm"
    return arch


def _extract_macro_body(text, name):
    marker = f"{name}!"
    pos = text.find(marker)
    if pos < 0:
        raise ValueError(f"Missing {marker} declaration.")
    open_brace = text.find("{", pos + len(marker))
    if open_brace < 0:
        raise ValueError(f"Malformed {marker} declaration.")
    depth = 0
    for index in range(open_brace, len(text)):
        ch = text[index]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return text[open_brace + 1:index]
    raise ValueError(f"Unterminated {marker} declaration.")


def _parse_string_list(text):
    return re.findall(r'"([^"]+)"', text)


def _parse_avx2_byte_put(root):
    path = root / _AVX2_BYTE_PUT
    body = _extract_macro_body(path.read_text(encoding="utf-8"), "declare_byte_put")
    pattern = re.compile(
        r'"([^"]+)"\s*=>\s*\{\s*'
        r'id:\s*"([^"]+)",\s*'
        r'isa:\s*"([^"]+)",\s*'
        r'features:\s*\[([^\]]+)\],\s*'
        r'constraints:\s*"([^"]+)",',
        re.DOTALL,
    )
    entries = []
    for variant, body_id, isa, features, constraints in pattern.findall(body):
        entries.append({
            "family": "subpel.byte-put",
            "operation": "subpel.byte-put",
            "variant": variant,
            "body_id": body_id,
            "target": "x86_64",
            "isa": isa,
            "required_features": _parse_string_list(features),
            "constraints": constraints,
            "suite": "splot_recon",
            "source_file": str(_AVX2_BYTE_PUT),
        })
    if not entries:
        raise ValueError(f"No byte-put entries found in {_AVX2_BYTE_PUT}.")
    return entries


def _parse_neon_byte_put(root):
    path = root / _NEON_BYTE_PUT
    text = path.read_text(encoding="utf-8")
    body = _extract_macro_body(text, "declare_neon_families")
    shared_match = re.search(
        r'shared:\s*\{\s*'
        r'variant:\s*"([^"]+)",\s*'
        r'isa:\s*"([^"]+)",\s*'
        r'features:\s*\[([^\]]+)\],\s*'
        r'constraints:\s*"([^"]+)",?\s*\}',
        body,
        re.DOTALL,
    )
    if not shared_match:
        raise ValueError(f"Missing shared declaration in {_NEON_BYTE_PUT}.")
    shared_variant, shared_isa, shared_features, shared_constraints = shared_match.groups()
    family_pattern = re.compile(
        r'\w+\s*=>\s*\{\s*'
        r'cap:\s*\d+,\s*'
        r'variant:\s*"([^"]+)",\s*'
        r'isa:\s*"([^"]+)",\s*'
        r'features:\s*\[([^\]]+)\],\s*'
        r'constraints:\s*"([^"]+)",\s*'
        r'method:\s*\w+,?\s*\}',
        re.DOTALL,
    )
    families = [
        (variant, isa, _parse_string_list(features), constraints)
        for variant, isa, features, constraints in family_pattern.findall(body)
    ]
    if not families:
        raise ValueError(f"No NEON families found in {_NEON_BYTE_PUT}.")
    callables = []
    for match in re.finditer(r"const\s+CALLABLE:\s*&'static\s+str\s*=\s*([^;]+);", text):
        callables.extend(re.findall(r'"(subpel\.[^"]+\.neon)"', match.group(1)))
    if not callables:
        raise ValueError(f"No NEON Job callables found in {_NEON_BYTE_PUT}.")
    entries = []
    for callable_name in dict.fromkeys(callables):
        operation = _NEON_CALLABLE_OP.get(callable_name, callable_name.removesuffix(".neon"))
        for variant, isa, features, constraints in families:
            entries.append({
                "family": "subpel.byte-put.neon",
                "operation": operation,
                "variant": variant,
                "body_id": f"{callable_name}.{variant}",
                "target": "aarch64",
                "isa": isa,
                "required_features": list(features),
                "constraints": constraints,
                "suite": "splot_recon",
                "source_file": str(_NEON_BYTE_PUT),
            })
        if callable_name == "subpel.byte.neon":
            entries.append({
                "family": "subpel.byte-put.neon",
                "operation": operation,
                "variant": shared_variant,
                "body_id": f"{callable_name}.{shared_variant}",
                "target": "aarch64",
                "isa": shared_isa,
                "required_features": _parse_string_list(shared_features),
                "constraints": shared_constraints,
                "suite": "splot_recon",
                "source_file": str(_NEON_BYTE_PUT),
            })
    return entries


def _parse_wide_kernels(root):
    path = root / _WIDE_KERNELS
    body = _extract_macro_body(path.read_text(encoding="utf-8"), "wide_kernels")
    entries = []
    for field in re.findall(r"^\s*([a-z0-9_]+)\s*\([^)]*\)\s*:", body, re.MULTILINE):
        entries.append({
            "family": "wide_kernels",
            "operation": f"wide.{field}",
            "variant": "avx512",
            "body_id": f"wide.{field}.avx512",
            "target": "x86_64",
            "isa": "avx512",
            "required_features": ["avx512"],
            "constraints": "decoder-selected wide AVX-512 kernel",
            "suite": "splot_recon",
            "source_file": str(_WIDE_KERNELS),
        })
    if not entries:
        raise ValueError(f"No wide_kernels entries found in {_WIDE_KERNELS}.")
    return entries


def load_declarations(root):
    root = Path(root)
    declarations = [
        *_parse_avx2_byte_put(root),
        *_parse_neon_byte_put(root),
        *_parse_wide_kernels(root),
    ]
    seen = set()
    for decl in declarations:
        body_id = decl["body_id"]
        if body_id in seen:
            raise ValueError(f"Duplicate declared kernel body ID: {body_id}")
        seen.add(body_id)
    return declarations


def operation_for_workload(workload_id):
    if not workload_id:
        return None
    if workload_id.startswith("subpel/8/"):
        op = workload_id.rsplit("/", 1)[-1]
        if op in ("byte-put", "paired-put", "compound-cell", "compound-strips", "cell-windows", "cell-program"):
            return f"subpel.{op}"
        return None
    if workload_id.startswith("wide/"):
        parts = workload_id.split("/")
        if len(parts) >= 2:
            return f"wide.{parts[1]}"
    return None


def validate_declared_rows(rows, declarations, default_target=None):
    by_id = {decl["body_id"]: decl for decl in declarations}
    declared_op_targets = {(decl["operation"], decl["target"]) for decl in declarations}
    for row in rows:
        producer = row.get("producer") or {}
        target = producer.get("target") or default_target
        arch = target_arch(target)
        impl = row.get("implementation")
        if impl in by_id and arch is not None and by_id[impl]["target"] != arch:
            raise ValueError(
                f"{row['selector']}: declared body {impl!r} targets {by_id[impl]['target']!r}, "
                f"incompatible with producer target {target!r}."
            )
        op = operation_for_workload(row.get("workload_id"))
        if (arch is not None and (op, arch) in declared_op_targets
                and row.get("production_dispatch") is False
                and row.get("implementation_kind") == "native-simd"):
            decl = by_id.get(impl)
            if decl is None or decl["operation"] != op or decl["target"] != arch:
                raise ValueError(
                    f"{row['selector']}: direct native body {impl!r} is not declared for "
                    f"{op!r} on target {target!r}."
                )


def _policy_allows(arch, resolved_backend, required_features):
    if not resolved_backend or resolved_backend == "unknown":
        return None
    table = _X86_POLICY_FEATURES if arch == "x86_64" else _ARM_POLICY_FEATURES if arch == "aarch64" else None
    if table is None or resolved_backend not in table:
        return None
    return set(required_features) <= table[resolved_backend]


def evaluate_runnable(decl, producer, resolved_backend):
    arch = target_arch(producer.get("target"))
    if arch is None:
        return "unknown", "unknown"
    compiled = arch == decl["target"]
    if not compiled:
        return False, False
    policy_ok = _policy_allows(arch, resolved_backend, decl["required_features"])
    if policy_ok is False:
        return True, False
    host_features = producer.get("host_features")
    if host_features is None:
        return True, "unknown"
    saw_unknown = False
    for feature in decl["required_features"]:
        key = _HOST_FEATURE_KEY.get(feature, feature)
        flag = host_features.get(key)
        if flag is False:
            return True, False
        if flag is None:
            saw_unknown = True
    if saw_unknown:
        return True, "unknown"
    if policy_ok is None:
        return True, "unknown"
    return True, True


def _producer_key(row):
    producer = row.get("producer") or {}
    host_features = producer.get("host_features")
    features_key = None if host_features is None else tuple(sorted(host_features.items()))
    affinity = producer.get("affinity_cpus")
    affinity_key = None if affinity is None else tuple(affinity)
    return (
        row.get("suite") or "unknown",
        producer.get("target") or "unknown",
        producer.get("binary_sha256") or "unknown",
        tuple(producer.get("cpu") or ()),
        producer.get("profile") or "unknown",
        row.get("requested_policy") or "unknown",
        row.get("resolved_backend") or "unknown",
        features_key,
        affinity_key,
    )


def build_inventory(rows, declarations, *, verified_rows=()):
    rows = list(rows)
    validate_declared_rows(rows, declarations)
    verified_by_key = {}
    for row in (*rows, *verified_rows):
        if row.get("mode") != "verify":
            continue
        producer = row.get("producer") or {}
        binary = producer.get("binary_sha256")
        if not binary:
            continue
        key = (
            row.get("suite") or "unknown",
            producer.get("target") or "unknown",
            binary,
            row.get("implementation"),
        )
        verified_by_key.setdefault(key, set()).add(binary)

    by_producer = {}
    for row in rows:
        key = _producer_key(row)
        by_producer.setdefault(key, []).append(row)

    entries = []
    for key in sorted(by_producer, key=lambda item: tuple("" if v is None else str(v) for v in item)):
        group = by_producer[key]
        producer = group[0].get("producer") or {}
        suite, target, binary, cpu, profile, requested_policy, resolved_backend, _, _ = key
        for decl in declarations:
            if suite != "unknown" and decl["suite"] != suite:
                continue
            compiled, runnable = evaluate_runnable(decl, producer, resolved_backend)
            op = decl["operation"]
            op_rows = [row for row in group if operation_for_workload(row.get("workload_id")) == op]
            body_rows = [
                row for row in group
                if row["implementation"] == decl["body_id"]
                and (row["descriptor"] or {}).get("parity") is True
            ]
            exact_cases = sorted({row["selector"] for row in body_rows})
            workloads = sorted({row["workload_id"] for row in op_rows if row.get("workload_id")})
            production_chosen = {}
            for workload in workloads:
                dispatched = sorted({
                    row["implementation"] for row in op_rows
                    if row.get("workload_id") == workload and row.get("production_dispatch") is True
                })
                if not dispatched:
                    production_chosen[workload] = "unknown"
                elif len(dispatched) == 1:
                    production_chosen[workload] = dispatched[0]
                else:
                    production_chosen[workload] = dispatched
            verified = sorted(verified_by_key.get((suite, target, binary, decl["body_id"]), ()))
            if compiled is False:
                coverage = "not-compiled"
            elif runnable is False:
                coverage = "not-runnable"
            elif exact_cases:
                coverage = "covered"
            elif runnable is True:
                coverage = "missing"
            else:
                coverage = "unknown"
            producer_out = {
                "target": target,
                "binary_sha256": binary,
                "cpu": list(cpu),
                "profile": profile,
                "requested_policy": requested_policy,
                "resolved_backend": resolved_backend,
                "host_features": producer.get("host_features"),
            }
            if "affinity_cpus" in producer:
                producer_out["affinity_cpus"] = producer["affinity_cpus"]
            entries.append({
                "suite": decl["suite"],
                "operation": op,
                "body_id": decl["body_id"],
                "target": decl["target"],
                "required_features": decl["required_features"],
                "constraints": decl["constraints"],
                "producer": producer_out,
                "compiled": compiled,
                "runnable": runnable,
                "coverage": coverage,
                "exact_cases": exact_cases,
                "production_chosen": production_chosen or "unknown",
                "verified_binaries": verified if verified else "unknown",
            })
    return entries


def text_inventory(entry):
    features = "+".join(entry["required_features"])
    producer = entry["producer"]
    binary = producer["binary_sha256"][:12] if producer["binary_sha256"] != "unknown" else "unknown"
    verified = (
        ",".join(digest[:12] for digest in entry["verified_binaries"])
        if isinstance(entry["verified_binaries"], list) else entry["verified_binaries"]
    )
    chosen = entry["production_chosen"]
    if isinstance(chosen, dict):
        chosen_text = ",".join(f"{w}={v}" for w, v in sorted(chosen.items()))
    else:
        chosen_text = str(chosen)
    return "\t".join([
        entry["operation"],
        entry["body_id"],
        entry["target"],
        features,
        f"compiled={entry['compiled']}",
        f"runnable={entry['runnable']}",
        f"coverage={entry['coverage']}",
        f"cases={len(entry['exact_cases'])}",
        f"verified={verified}",
        f"producer={producer['target']}:{binary}({producer['requested_policy']}->{producer['resolved_backend']})",
        f"chosen={chosen_text}",
        entry["constraints"],
    ])
