# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Collect final native release evidence for the registered kernels."""

import collections
import hashlib
import importlib.util
import itertools
import json
import os
from pathlib import Path
import subprocess
import sys
from statistics import median
import time


ROOT = Path.cwd()
sys.path.insert(0, str(ROOT / "scripts"))
from kernel_linux import cpu_info
from kernel_provenance import file_digest
from kernel_selection import alternative_groups
from kernel_stats import implementation_source, order, percentile

spec = importlib.util.spec_from_file_location("kernel_cli", ROOT / "scripts/kernel-suite.py")
cli = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cli)

WRAPPERS = (
    "recon/pc-wiener-rows/8bit/32x4/word",
    "recon/wiener-ns-luma/8bit/32x4/packed-cells/word",
)
BOUNDARIES = {
    "cdf/read-32/3/repeated/update=false",
    "cdf/read-32/6/repeated/update=true",
    "cdf/read-32/8/repeated/update=true",
    "encode/8/sad_row/4/5-candidates",
    "encode/8/sad_row/4/6-candidates",
    "encode/8/sad_row/8",
    "encode/8/nearest_colours/sorted4/16",
    "encode/8/nearest_colours/sorted8/256",
    "encode/8/cctx_stats/64",
    "encode/8/mask_moments/16",
    "recon/wiener_ns_chroma_bound/8bit/13x7/filter0",
    "recon/wiener_ns_chroma_bound/8bit/32x32/filter0",
}
CLIPS = {
    "MountainBike_1920x1080_30fps_8bit_qp135_130f.ivf":
        "1230bd1ecfe9ec59f54e9aa2c78829603f4d246fb8c72b700dbd56ecc10f9db7",
    "ToddlerFountain_1920x1080_2997fps_10bit_420_qp135_130f.ivf":
        "c421d13fb87f25cfe761ef97ed0b69b2dae9b0cc171edac5638323f0d44166e6",
}


def build_fixtures(root, suites):
    command = cli.build_command("release", suites)
    cargo = subprocess.check_output(command, cwd=root, text=True)
    return {name: Path(path).resolve() for name, path in cli.executables(cargo, suites).items()}


def build_cli(root):
    subprocess.run(["cargo", "build", "--release", "--locked", "-p", "splot-cli"],
                   cwd=root, check=True)
    return root / "target/release/splot"


def discover(binaries, policies):
    for suite, binary in binaries.items():
        for policy in policies(suite):
            env = {**os.environ, "SPLOT_SIMD": policy, "SPLOT_KERNEL_JSON": "2"}
            yield from cli.run_suite(binary, suite, cli.SUITES[suite], env, ROOT, "list")


def direct(row):
    return (row["production_dispatch"] is False
            and row["implementation_kind"] in {"generic-simd", "native-simd", "packed",
                                               "scalar", "composite"}
            and not row["selector"].endswith(("/scalar", "/reference", "/copy", "/restore"))
            and row["implementation"] not in {"unknown", "copy-only", "scalar", "reference"})


def ledger(rows):
    pairs = []
    for group in alternative_groups(rows):
        workload = group["workload_id"]
        policies = collections.defaultdict(dict)
        for row in group.pop("alternatives"):
            if direct(row):
                choices = policies[row["requested_policy"]]
                key = implementation_source(row)
                previous = choices.get(key)
                if previous is None or len(row["selector"]) < len(previous["selector"]):
                    choices[key] = row
        seen = set()
        for sources in policies.values():
            for left, right in itertools.combinations(sorted(sources, key=repr), 2):
                if left[0] == right[0] or (left, right) in seen:
                    continue
                seen.add((left, right))
                cases = [sources[left], sources[right]]
                entry = {**group, "cases": cases, "screen": "available"}
                if workload.startswith("wide/"):
                    entry["screen"] = "prior wide qualification"
                elif all(row["implementation"].startswith("cdf.packed-word") for row in cases):
                    entry["screen"] = "same packed read with distinct reuse states"
                pairs.append(entry)
    selected = {}
    for entry in pairs:
        if entry["screen"] != "available":
            continue
        a, b = entry["cases"]
        # A forced policy can change a portable SIMD instantiation without changing the source pair.
        def body(row):
            name, _, isa = implementation_source(row)
            suffix = f".{isa}"
            return name.removesuffix(suffix)

        work = entry["workload_id"]
        key = (entry["suite"], *sorted((body(a), body(b))), work if work in BOUNDARIES else "")
        selected.setdefault(key, entry)
    for entry in selected.values():
        entry["screen"] = "selected"
        entry["reason"] = ("check a geometry or mode boundary" if entry["workload_id"] in BOUNDARIES
                           else "one admitted geometry for this callable pair")
    return pairs


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def compare(out, index, suite, before, after, a, b, policy):
    command = [sys.executable, "scripts/compare-kernels.py", "--suite", suite, "--test", cli.SUITES[suite],
               f"--before-case={before}", f"--after-case={after}",
               "--before-backend", policy, "--after-backend", policy,
               "--pairs", "6", "--repeats", "2", "--control",
               "--raw-file", str(out / f"{index:02}.jsonl"),
               "--host-file", str(out / f"{index:02}.host.json"), str(a), str(b)]
    with (out / f"{index:02}.log").open("w") as log:
        result = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT)
    return result.returncode


def screen_final(out):
    plan = json.loads(Path(__file__).with_name("audit-native-x86-plan.json").read_text())
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    assert revision == plan["revision"]
    out.mkdir()
    suites = {name: cli.SUITES[name] for name in sorted({p["suite"] for p in plan["pairs"]})}
    binaries = build_fixtures(ROOT, suites)
    rows = list(discover(binaries, lambda suite: ["auto" if suite == "splot_encode" else "avx2"]))
    with (out / "release-inventory.jsonl").open("w") as evidence:
        for row in rows:
            print(json.dumps(row), file=evidence)
    from kernel_selection import preferred_rows

    identities = {(row["suite"], row["selector"]): row for row in preferred_rows(rows)}
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    assert os.sched_getaffinity(0) == {cpu}
    models, features = cpu_info({str(cpu)})
    same_cpu = models == plan["historical_cpu_model"] and features == plan["historical_cpu_features"]
    manifest = dict(revision=revision, profile="release", cpu=cpu, cpu_model=models, cpu_features=features,
                    rustc=subprocess.check_output(["rustc", "-vV"], text=True).strip(),
                    binaries={suite: file_digest(path) for suite, path in binaries.items()})
    write_json(out / "manifest.json", manifest)
    keys = ("suite", "selector", "workload_id", "descriptor", "input_fingerprint",
            "implementation", "implementation_kind", "implementation_isa", "production_dispatch")

    def digest(row):
        return hashlib.sha256(json.dumps([row[key] for key in keys], sort_keys=True).encode()).hexdigest()

    with (out / "decisions.jsonl").open("w") as evidence:
        errors = []
        for i, pair in enumerate(plan["pairs"], 1):
            suite, before, after = (pair[key] for key in ("suite", "before", "after"))
            a, b = [identities[suite, selector] for selector in (before, after)]
            assert direct(a) and direct(b) and implementation_source(a) != implementation_source(b)
            for key in ("workload_id", "descriptor", "input_fingerprint", "requested_policy"):
                assert a[key] == b[key], f"{before} and {after} differ in {key}."
            prior = pair.get("prior")
            reuse = same_cpu and prior and [digest(a), digest(b)] == prior["side_sha256"]
            status = "reused" if reuse else "timed"
            print(f"{i:02} {status} {before} / {after}", flush=True)
            if not reuse and compare(out, i, suite, before, after, binaries[suite], binaries[suite],
                                     a["requested_policy"]):
                errors.append(i)
                status = "failed"
            row = {**pair, "number": i, "status": status}
            if reuse:
                row["historical_run"] = plan["historical_run"]
                row["historical_revision"] = plan["historical_revision"]
            print(json.dumps(row), file=evidence, flush=True)
        if errors:
            raise SystemExit(f"Comparison errors in logs {errors}.")


def check_stream(out, clip, binaries):
    def command(binary, mode):
        return [str(binary), "decode", "--threads=1", "--skip-film-grain",
                f"--output-format={mode}", str(clip)]

    inspect = subprocess.check_output([binaries["B"], "inspect", "--json", clip], text=True)
    headers = json.loads(inspect)
    obu_counts = collections.Counter(row["header"]["obu_type"] for row in headers if "header" in row)

    def grain_flags(record):
        if isinstance(record, dict):
            for key, value in record.items():
                if key == "apply_grain":
                    yield value
                yield from grain_flags(value)
        if isinstance(record, list):
            for part in record:
                yield from grain_flags(part)

    flags = list(grain_flags(headers))
    assert flags and not any(flags), f"Unexpected frame grain flags for {clip.name}."
    assert not any("FilmGrain" in kind for kind in obu_counts), f"Unexpected grain OBU in {clip.name}."

    reference = None
    for label, binary in binaries.items():
        report = out / f"{clip.stem}.{label}.hash.json"
        with report.open("w") as dest:
            subprocess.run([*command(binary, "hash"), "--json"], stdout=dest, check=True)
        record = json.loads(report.read_text())
        assert record["selected_thread_policy"] == "1"
        assert len(record["frames"]) == 130 and all(frame["hashes"] for frame in record["frames"])
        if reference is not None:
            assert record == reference, f"Frame hashes differ for {clip.name}."
        reference = record

    def run(label):
        binary = binaries["A" if label == "control" else label]
        start = time.perf_counter_ns()
        subprocess.run(command(binary, "null"), stdout=subprocess.DEVNULL, check=True)
        return time.perf_counter_ns() - start

    run("A")
    run("B")
    labels = ("A", "B", "control")
    samples = []
    for index in range(6):
        samples.append({labels[i]: run(labels[i]) for i in order(index, True)})
    paired = [100 * (row["B"] / row["A"] - 1) for row in samples]
    aa = [100 * (row["control"] / row["A"] - 1) for row in samples]
    result = dict(clip=clip.name, sha256=file_digest(clip), threads=1, frames_verified=130,
                  obu_counts=obu_counts, apply_grain=flags, palette_use="not observed by the inspector",
                  samples_ns=samples, paired_percent=paired, control_percent=aa,
                  paired_median_percent=median(paired),
                  control_absolute_p90_percent=percentile(list(map(abs, aa)), 0.9))
    write_json(out / f"{clip.stem}.wall.json", result)
    print(result, flush=True)


def main():
    baseline, wrapper, out = (Path(arg).resolve() for arg in sys.argv[1:])
    out.mkdir(parents=True)
    kernels = build_fixtures(ROOT, cli.SUITES)
    prior = build_fixtures(wrapper, {"splot_recon": cli.SUITES["splot_recon"]})
    binaries = {"A": build_cli(baseline), "B": build_cli(ROOT)}
    clips = []
    for name, digest in CLIPS.items():
        url = f"https://github.com/EwoutH/AV2/releases/download/hd-streams-2026-10/{name}"
        clip = out.parent / name
        subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location",
                        "--retry", "3", "--output", str(clip), url], check=True)
        assert file_digest(clip) == digest, f"Input digest differs for {name}."
        clips.append(clip)

    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    assert os.sched_getaffinity(0) == {cpu}
    models, features = cpu_info({str(cpu)})
    manifest = dict(cpu=cpu, cpu_model=models, cpu_features=features, profile="release",
                    rustc=subprocess.check_output(["rustc", "-vV"], text=True).strip(),
                    decode_policy="Auto", revisions={
                        label: subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=path,
                                                       text=True).strip()
                        for label, path in {"A": baseline, "B": ROOT, "wrapper_before": wrapper}.items()},
                    binary_sha256={label: file_digest(path) for label, path in binaries.items()},
                    fixture_sha256={suite: file_digest(path) for suite, path in kernels.items()},
                    wrapper_before_sha256=file_digest(prior["splot_recon"]))
    write_json(out / "manifest.json", manifest)
    env = {**os.environ, "SPLOT_SIMD": "auto", "SPLOT_KERNEL_JSON": "2"}
    probe = cli.run_suite(kernels["splot_recon"], "splot_recon", cli.SUITES["splot_recon"],
                          env, ROOT, "list")
    auto = {row["resolved_backend"] for row in probe}
    policies = ["avx2", "avx512"] if "avx512" in auto else ["avx2"]
    rows = list(discover(kernels, lambda suite: ["auto"] if suite == "splot_encode" else
                         ["avx2"] if suite == "splot_core" else policies))
    with (out / "release-inventory.jsonl").open("w") as file:
        for row in rows:
            print(json.dumps(row), file=file)
    pairs = ledger(rows)
    selected = [entry for entry in pairs if entry["screen"] == "selected"]
    direct_wiener = [entry for entry in selected if
                     any(row["selector"].endswith("/word-avx2") for row in entry["cases"])]
    assert len(direct_wiener) == 2, "Expected both bound Wiener word alternatives."
    for index, entry in enumerate(selected, 1):
        entry["log_number"] = index
    write_json(out / "direct-ledger.json", pairs)
    wrapper_offset = len(selected)
    write_json(out / "wrapper-comparisons.json",
               {wrapper_offset + i: label for i, label in enumerate(WRAPPERS, 1)})
    errors = []
    for entry in selected:
        i = entry["log_number"]
        if (i - 1) % 72 == 0:
            print(f"Start batch {(i - 1) // 72 + 1} at pair {i} of {len(selected)}.", flush=True)
        a, b = entry["cases"]
        suite = entry["suite"]
        result = compare(out, i, suite, a["selector"], b["selector"], kernels[suite], kernels[suite],
                         a["requested_policy"])
        if result:
            errors.append(i)
    for i, label in enumerate(WRAPPERS, wrapper_offset + 1):
        result = compare(out, i, "splot_recon", label, label, prior["splot_recon"],
                         kernels["splot_recon"], "avx2")
        if result:
            errors.append(i)
    for clip in clips:
        check_stream(out, clip, binaries)
    print(f"Screened {len(selected)} direct pairs and {len(WRAPPERS)} production wrappers.", flush=True)
    if errors:
        raise SystemExit(f"Comparison errors in logs {errors}.")


if __name__ == "__main__":
    if sys.argv[1] == "--screen-only":
        screen_final(Path(sys.argv[2]).resolve())
    else:
        main()
