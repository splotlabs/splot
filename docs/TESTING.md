# Testing

## Layers

1. Parser unit tests: positive, negative, and EOF cases for syntax parsers.
2. Property tests and fuzz targets: malformed input returns errors/reports and
   never panics.
3. CLI integration tests: exit codes, JSON/text rendering, `inspect`, `validate`,
   `explain`, and narrow `decode` output behavior.
4. Conformance corpus: committed validator vectors under `tests/conformance/`.
5. Decoder-output oracle: `tests/conformance/decoder-oracle.toml` stores AVM raw
   output hashes. CI compares `splot` output with the committed hashes.
6. Encoder differential testing: CI decodes encoder streams with a pinned
   `avmdec`. The `avm_*` tests of `splot-encode` cover each coding tool.
   `scripts/check-encoder-avm.py` encodes natural and screen clips with the CLI.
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

`cargo xtask fuzz` requires nightly and `cargo-fuzz`. A command fails when a
tool that it needs is missing. CI runs registered fuzz-target smoke jobs
separately.

## Isolated SIMD kernels

Use `list --implementation ID` to see every matching selector. Reproduce saved results with the same host, build flags, profile, and SIMD policy.

```sh
export SPLOT_SIMD=auto
PROFILE=release CASE=encode/8/diff_mask/16/simd
python3 scripts/kernel-suite.py list --implementations --profile "$PROFILE"
python3 scripts/kernel-suite.py verify --profile "$PROFILE" --suite splot_encode --case "$CASE" --exact
python3 scripts/kernel-suite.py time --profile "$PROFILE" --suite splot_encode --case "$CASE" --exact
```

Use `list --alternatives` for matching inputs and `list --inventory` for declared architecture coverage. Export catalogs with `list --snapshot` from clean checkouts of the same revision. Pass each file with `--catalog` to any view. V2 records Cargo artifact profiles, features, build overrides, and config hashes. Private or unrecognized flag values have hashes. Keep custom configs for replay. V1 omits these settings.

### Compare release implementations and revisions

Use comparable commits for `BASE` and `HEAD`. Build only trusted revisions on
the benchmark host. Cargo uses each revision's configuration and runs build
code before parity checks, with access to your account's files and credentials.
Build and run untrusted revisions in an isolated environment. Use a new output
directory per run.

With `--dirty`, the snapshot skips `metadata.json`, `raw.jsonl`, `summary.md`,
`replay.txt`, and `diagnostics.log` in recognized report directories. The new
report's `diagnostics.log` lists the skipped paths. Store ordinary inputs elsewhere.
Keep the cache and temporary files outside the source checkout.
Set `XDG_CACHE_HOME` and `TMPDIR` if necessary. The runner executes cached
binaries. Use a private cache and parent directory with write access only for
trusted users. Reuse a cache only if you trust its contents.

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

On Intel Linux, add `--core-class p --cpu "$CPU"`. On Apple silicon, macOS
manages core placement. Compare within one host and core class. Repeat with
`--cpu-time` for process CPU time. Add `--perf-stat` or `--macos-counters`
on the respective host for separate counter runs.

`kernel-suite.py compare` runs one build and measurement session at a time
per cache directory. Keep other builds and measurements idle when using
separate caches, saved executables, or a profiler.

A negative change means faster. Require at least two repeats of six balanced
pairs. At least five pairs in each repeat must favor the same side across all
repeats. Each absolute paired median must exceed the 90th percentile of absolute
A/A changes. Report reset-only cases separately. Identical copies in one executable remain controls across policies.

For legacy fixtures, check parity first. Run `python3 scripts/compare-kernels.py "$BEFORE" "$AFTER" --test "$TEST" --case "$CASE" --cpu-time --control` to compare the same case in each executable.

Check the pinned 8-bit and 10-bit streams in [the conformance guide](CONFORMANCE.md).
Compare `decode --output-format hash` at 1 and 12 threads before claiming a
decoder speedup. Measure release decode separately with the same inputs and
arguments on each side.

### Profile one case

Use the timing executable if available. The case list gives the release
executable path and the actual libtest name. Stop if a command fails.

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
PYTHONPATH=scripts python3 -c '
import sys
from kernel_records import exact_record
row = exact_record(sys.stdin.read(), sys.argv[1], "splot_decode", sys.argv[2])
if row.get("calls") != int(sys.argv[3]):
    raise SystemExit("Incorrect fixed call count.")
print(row)' "$CASE" "$TEST" "$CALLS" < kernel-run.log
```

Check the reported implementation. Keep the executable, case, and backend for
profiling. Increase the call count if needed. Run paired timing without a profiler.
Use separate N and 2N runs for counter deltas per call.
On Intel Linux, set `CPU` to an allowed logical CPU listed in
`/sys/bus/event_source/devices/cpu_core/cpus`. Check events with `perf list`.

```sh
taskset -c "$CPU" perf stat -e cpu_core/cycles/u,cpu_core/instructions/u -- \
  "$BIN" "$TEST" --exact --ignored --nocapture --test-threads=1
taskset -c "$CPU" perf record -e cpu_core/cycles/u -o kernel.perf -- \
  "$BIN" "$TEST" --exact --ignored --nocapture --test-threads=1
perf report --stdio -i kernel.perf
perf annotate --stdio -i kernel.perf
```

If counters are unavailable, record the reason and use `objdump -d -C "$BIN"`.
See the [perf stat manual](https://man7.org/linux/man-pages/man1/perf-stat.1.html).

On Apple silicon, find the CPU Counters template with `xcrun xctrace list templates`.
Use Instruments with the same executable, arguments, and environment, or run
this command. Pass a forced `SPLOT_SIMD` with `--env`.

```sh
xcrun xctrace record --template 'CPU Counters' --output kernel.trace \
  --env "SPLOT_KERNEL=$CASE" --env "SPLOT_KERNEL_CALLS=$CALLS" \
  --env SPLOT_KERNEL_EXACT=1 --env SPLOT_KERNEL_JSON=1 \
  --env RUST_MIN_STACK=16777216 --target-stdout kernel-trace.log \
  --launch -- "$BIN" "$TEST" --exact --ignored --nocapture --test-threads=1
```

If counters are unavailable, use the CPU Profiler or Time Profiler template.
Find the hot frames in Instruments or export the `time-profile` table with
`xcrun xctrace export`. Disassemble with `xcrun llvm-objdump -d --demangle "$BIN"`.
See [Apple's CPU profiling guide](https://developer.apple.com/documentation/xcode/addressing-cpu-bottlenecks).

Map samples to the timed executable. On macOS, subtract the image load address
and add the linked `__TEXT` address from `xcrun llvm-objdump --macho --private-headers "$BIN"`.
Inspect the caller if ThinLTO inlines the kernel. Check the vector work, feature
boundaries, spills, reloads, indirect calls, feature and bounds checks, copies, and tails.
Distinguish scalar sample work from control flow and stack accesses.

For stripped symbols, set `CARGO_PROFILE_RELEASE_STRIP=none` and
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` in a separate `CARGO_TARGET_DIR`.
Keep the optimization settings. Match the companion code to the timed artifact.
Report the command, commit, executable hash, code region, and any build differences.
Identify unsampled code as static evidence.

### Common workload selection

Use `verify --suite splot_recon --case byte-put` to verify every matching case on this host. Add `--exact` with a full label to verify one case. With `--case`, `time` and `screen` verify parity before they measure. Exact requests with old `recon_filter_kernels` labels can resolve to the test that now owns the case.
Use the same quick selection and compare its input fingerprints on Apple Silicon and Intel Linux.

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
| GDF | Both depths, 16×2 mixed classes with a reduced or full range, uniform classes with a full range, flat input, and a 64×8 active filter run | Six portable 16×2 cases that complement the quick target cases |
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

- paths of the files with the tests;
- fixtures or vector paths;
- diagnostic rule ids, when relevant.

`cargo xtask check-feature-status` rejects code stages marked `done` without
proof and paths that do not exist. `cargo xtask check-decoder-support` does the
same for `docs/DECODER-SUPPORT-MATRIX.toml`.

## Parser Rule

Parser changes need at least one runnable check that would fail if the parser
accepts malformed input, rejects valid input, or panics/truncates incorrectly.
Tiny mechanical one-line changes can rely on existing coverage only when the
existing test would fail on the changed behavior.
