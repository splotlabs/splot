# Testing

## Layers

1. Parser unit tests: positive, negative, and EOF cases for syntax parsers.
2. Property tests and fuzz targets: malformed input returns errors/reports and
   never panics.
3. CLI integration tests: exit codes, JSON/text rendering, `inspect`, `validate`,
   `explain`, and narrow `decode` output behavior.
4. Conformance corpus: committed validator vectors under `tests/conformance/`,
   with no AVM dependency in CI.
5. Decoder-output oracle: `tests/conformance/decoder-oracle.toml` stores AVM raw
   output hashes, but CI runs only `splot` against the committed hashes.
6. Local differential testing: AVM is the oracle, but live AVM runs are local and
   opt-in.
7. External streams: CI fetches upstream dav2d test data (HEAD) and pinned EwoutH/AV2 samples.
   `scripts/check-external-vectors.py` checks complete decoded output against
   recorded hashes. `tests/conformance/ewouth-av2.toml` records AVM SHA-256
   hashes and output sizes for all 88 samples at 1 and 7 threads.

## Commands

```bash
cargo test --workspace --all-targets --locked
cargo test --doc --workspace --locked
cargo xtask conformance
cargo xtask fuzz --time 30
cargo xtask ci
```

`cargo xtask fuzz` requires nightly and `cargo-fuzz`; it is run-if-present
locally. CI runs registered fuzz-target smoke jobs separately.

## Isolated SIMD kernels

Use `list` to find cases and `screen` for fast exploration.

```sh
python3 scripts/kernel-suite.py list --suite splot_decode --case gdf --json
python3 scripts/kernel-suite.py screen --suite splot_decode --case gdf
```

### Compare release implementations and revisions

Run both GDF depths. The comparison checks the selected output and the
workload identity before timing. Use a new output directory for each run.

```sh
for depth in Eight Ten; do
  python3 scripts/kernel-suite.py compare --suite splot_decode \
    --before-case "gdf/portable/mixed/$depth/16x2" \
    --after-case "gdf/target/mixed/$depth/16x2" \
    --pairs 6 --repeats 2 --control --out "gdf-$depth"
done
python3 scripts/kernel-suite.py compare --suite splot_decode \
  --base "$BASE" --head "$HEAD" --case gdf/target/mixed/Eight/16x2 \
  --pairs 6 --repeats 2 --control --out gdf-revisions
python3 scripts/kernel-suite.py report gdf-revisions
```

Set `BASE` and `HEAD` to commits with comparable fixtures. On Intel Linux,
add `--core-class p --cpu "$CPU"` and select a P-core as described below.
Repeat with `--cpu-time` to measure process CPU time per call.
Use `--perf-stat` on Linux or `--macos-counters` on macOS to collect counters
in separate child executions. On Apple silicon, macOS manages core placement.
Compare results within one host and core class.

A negative paired change means the candidate took less time. For a repeatable
change, require at least two fresh repeats of six balanced pairs. Require the
same direction in at least five pairs in each repeat. Also require each repeat's
absolute paired median to exceed the 90th percentile of the absolute A/A changes.
The A/A control repeats the full baseline to estimate noise. Measure a separate
reset-only case, such as `gdf/reset/mixed/Eight/16x2`, to estimate copy cost.
Report the full and reset-only times separately.

To compare saved executables for a legacy fixture, use
`compare-kernels.py BEFORE AFTER --test TEST --case CASE --cpu-time --control`.
Run the family's parity tests and use the exact same fixture at both revisions.
For fixed work, the runner subtracts time for N calls from time for 2N calls.
Increase N if the CPU-time difference is below 100 ms.

Check the pinned 8-bit and 10-bit streams in [the conformance guide](CONFORMANCE.md).
Compare `decode --output-format hash` at 1 and 12 threads before claiming a
decoder speedup. Measure release decode separately with the same inputs and
arguments on each side.

### Profile one case

Use the executable from the timing report if available. Otherwise, ask Cargo for
the release test executable through the case list. Read the actual libtest name
from the JSON record. Stop if a command fails.

```sh
CASE=gdf/target/mixed/Eight/16x2
CALLS=10000000
python3 scripts/kernel-suite.py list --suite splot_decode --case "$CASE" \
  --profile release --exact --json --binaries > kernel-case.json 2> kernel-build.log
TEST=$(python3 -c 'import json, sys; print(json.load(sys.stdin)["test"])' < kernel-case.json)
BIN=$(awk -F '\t' '$1 == "splot_decode" && NF == 2 { print $2 }' kernel-build.log)
test -x "$BIN"

export SPLOT_KERNEL="$CASE" SPLOT_KERNEL_CALLS="$CALLS"
export SPLOT_KERNEL_EXACT=1 SPLOT_KERNEL_JSON=1 RUST_MIN_STACK=16777216
unset SPLOT_KERNEL_LIST SPLOT_KERNEL_SCREEN SPLOT_KERNEL_SMOKE SPLOT_KERNEL_VERIFY
"$BIN" "$TEST" --exact --ignored --nocapture --test-threads=1 > kernel-run.log
PYTHONPATH=scripts python3 - "$CASE" "$TEST" "$CALLS" <<'PY'
import sys
from pathlib import Path
from kernel_records import exact_record

case, test, calls = sys.argv[1:]
row = exact_record(Path("kernel-run.log").read_text(), case, "splot_decode", test)
if row.get("calls") != int(calls):
    raise SystemExit("Incorrect fixed call count.")
print(row)
PY
```

Check the one result record for the case and implementation. Use the same
executable, case, call count, and backend policy for profiling. Increase the call
count if the profiler collects too few samples. Run paired timing separately
without a profiler. Use separate N and 2N runs for counter deltas per call.

On Intel Linux, select an allowed logical CPU from
`/sys/bus/event_source/devices/cpu_core/cpus`. Set `CPU` to that P-core.
Use `perf list` to check the available events for `cpu_core`.

```sh
taskset -c "$CPU" perf stat -e cpu_core/cycles/u,cpu_core/instructions/u -- \
  "$BIN" "$TEST" --exact --ignored --nocapture --test-threads=1
taskset -c "$CPU" perf record -e cpu_core/cycles/u -o kernel.perf -- \
  "$BIN" "$TEST" --exact --ignored --nocapture --test-threads=1
perf report --stdio -i kernel.perf
perf annotate --stdio -i kernel.perf
```

If counters are unavailable, record the reason. Use `objdump -d -C "$BIN"`
to inspect the linked executable. See the [perf stat manual](https://man7.org/linux/man-pages/man1/perf-stat.1.html).

On Apple silicon, use `xcrun xctrace list templates` to find the installed
CPU Counters template. Use its name as shown. Run Instruments with the same
executable, arguments, and environment, or run this command.

```sh
xcrun xctrace record --template 'CPU Counters' --output kernel.trace \
  --env "SPLOT_KERNEL=$CASE" --env "SPLOT_KERNEL_CALLS=$CALLS" \
  --env SPLOT_KERNEL_EXACT=1 --env SPLOT_KERNEL_JSON=1 \
  --env RUST_MIN_STACK=16777216 --target-stdout kernel-trace.log \
  --launch -- "$BIN" "$TEST" --exact --ignored --nocapture --test-threads=1
```

If the timing uses a forced backend, set the same `SPLOT_SIMD` with `--env`.
If the counters or template are unavailable, use an installed CPU Profiler or
Time Profiler template to find hot addresses. Open the trace in Instruments.
Find the test process and the hot stack frames, or export the `time-profile`
table with `xcrun xctrace export` if the table is available. Use
`xcrun llvm-objdump -d --demangle "$BIN"` to inspect the linked executable.
See [Apple's CPU profiling guide](https://developer.apple.com/documentation/xcode/addressing-cpu-bottlenecks).

Inspect the sampled addresses in the executable that produced the timing.
On macOS, subtract the runtime image load address and add the linked
`__TEXT` address from `xcrun llvm-objdump --macho --private-headers "$BIN"`.
If ThinLTO inlines the kernel, inspect the hot caller and follow its loop.
Check the vector operations and target-feature boundary. Look for spills,
reloads, indirect calls, repeated feature checks, bounds checks, hidden copies,
and tail handling. Identify scalar control flow and stack accesses separately
from scalar sample processing. One mnemonic cannot identify the branch that ran.

Release builds strip symbols. If necessary, build a companion executable
with `CARGO_PROFILE_RELEASE_STRIP=none` and
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` in a separate `CARGO_TARGET_DIR`.
Keep the target, compiler flags, ThinLTO and codegen units. Record the differences
and compare the code around the sampled loop with the timing executable. Cite
the commit, executable hash, command, and observed hot region with the result.
Report a static inspection as such when samples cannot identify the hot region.

### Common workload selection

List the cases in `tests/perf/kernel-selection.toml`, then time the same
selection on Apple Silicon and Intel Linux. Compare the JSON input fingerprints.

```sh
python3 scripts/kernel-suite.py list --selection quick --json
python3 scripts/kernel-suite.py time --selection quick --json
python3 scripts/kernel-suite.py time --selection wider --json
```

The quick selection has 33 cases. Allow 5–10 seconds per host after the release
build. The wider selection adds 26 cases and runs independently. The runner
checks parity for all selected cases before it starts a timed run. Each row
keeps its own selector, depth, and result.

| Family | Quick selection | Wider selection |
| --- | --- | --- |
| GDF | Both depths, 16×2 mixed classes with a reduced or full range, uniform classes with a full range, flat input, and a 64×8 active filter run | More portable and target pairs for 16×2 |
| Motion compensation | Both depths, 4×16 compact interior and 8×32 clamped border with a one-sample offset and 1,984-sample pitch | 1,920-sample interior, repeated 1,984-sample border, and 64×64 interior |
| Inverse transform | Both depths, 32×32 DC, sparse, dense, and zero skip, plus the copy control and a 10-bit input above the narrow limit | 4×4 and 8×8 dense blocks and 16×16 coefficient prefixes |
| Encoder difference mask | Both depths, 15, 16, and 17 `u16` input samples | 7, 8, 9, and 256 samples |

The 8×32 rotating case advances through 32 independent input and destination
pairs in order. The JSON gives logical sample bytes and initialized buffer spans.
Logical bytes exclude row padding, scratch, and CPU cache traffic. The repeated
case uses the same layout with one pair. This selection omits scaled motion,
compound prediction, and transforms with a 64-sample side. Active transform
adds include the prediction copy. The zero case measures the add call alone.

## Proof

When a feature stage becomes `done`, record proof in
`docs/IMPLEMENTATION-MATRIX.toml`:

- test modules or integration tests;
- reproducible commands;
- fixtures or vector paths;
- diagnostic rule ids, when relevant.

`cargo xtask check-feature-status` rejects code stages marked `done` without
proof.

## Parser Rule

Parser changes need at least one runnable check that would fail if the parser
accepts malformed input, rejects valid input, or panics/truncates incorrectly.
Tiny mechanical one-line changes can rely on existing coverage only when the
existing test would fail on the changed behavior.
