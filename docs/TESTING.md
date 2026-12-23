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

`cargo xtask fuzz` requires nightly and `cargo-fuzz`; a missing tool fails the
command. CI runs registered fuzz-target smoke jobs separately.

## Auto experiment v1 (ENC-PERF-HARNESS)

[The manifest](../tests/perf/auto-v1.toml) fixes the inputs and the comparison.
**The limits are provisional. Keep final evaluation sealed until the owner approves them.**
No other profile inherits these limits. This experiment supplies no public encoder option.

### Inputs and controls

Use Python 3.11 or later. Set `AVMDEC` to the decoder from the manifest revision.
Build it with the flags in the CI job `build-avmdec`. Store media outside Git.
Check the source terms before use. Publish only IDs, hashes and measurements.

```sh
cargo fast
python3 scripts/auto_corpus.py target/auto --avmdec "$AVMDEC" --baseline
target/release/splot encode target/auto/call.y4m --threads 1 --preset 6 --crf 30 --limit 65 -o target/auto/call.ivf
python3 scripts/check-encoder-avm.py target/auto/ivf --avmdec "$AVMDEC"
```

Omit `--baseline` for all training inputs. Use `--split validation` only after freezing a candidate.
Each hash includes the Y4M header and frames 0 through 64 in display order.
Use the header rate, including for decoded [EwoutH samples](../tests/conformance/ewouth-av2.toml).
The [Xiph collection](https://media.xiph.org/video/derf/) supplies native 4K prefixes.
All inputs are planar 4:2:0. Only `420p10` uses 10-bit little-endian samples.

Keep each `title` group together, including all sources of a composite.
Each mixed group starts with eight camera, title or screen frames.
Frames 8–39 show a desktop with a webcam inset. Frames 40–64 return to camera.
Use one source frame per output frame. Only the generator doubles the desktop dimensions.
Check recovery on the identical suffix with natural history and separately from the same saved state.
Report the first correct decision after each transition, misses, false triggers and extra setup bytes.
The `cuts` probe includes black, a fade, a flash, rapid cuts and thin subtitles.
Test the isolated 8×8 logo on black 4K, pan, stationary-center zoom and foreground rotation separately.
Use the manifest probe arguments instead of CRF defaults for buffer tests.
Test reconfiguration at the specified frame. Keep probes outside the primary score.

1. Start with P6 CRF, one sequence, one tile, no resize and default lookahead.
   Keep the same latency class, user locks, rate control and input schedule.
2. Run P5, P6, P7 and observe-only P6 on each baseline input.
   Check stock against the exact parent of each change. Repeat affected runs after preset or code changes.
3. Before fitting, record the static search space, trial budget, seeds and tie rule.
   Train on `train` only. Select the lowest-rate eligible fixed policy on validation at matched time.
   Freeze all policies, revisions and quotas before final evaluation. Never tune on final results.
4. Compare stock, observe-only, unused capabilities, the best fixed control, each candidate, their combination and legal shuffles.
   Keep action counts within eligibility, role and qindex strata. Report immovable strata and actual work.
5. For attribution, compare ordered manifests of frame roles, reference identities, filtering, permissions, horizon, waves and overlap.
   Reject a mismatch outside the declared intervention. Measure shared setup separately.
   Also encode continuously with normal downstream decisions. Only the continuous runs determine promotion.

### Native measurement

Use physical Apple M2 Max hardware on macOS and a physical Core i7-12700H.
Verify native arm64 and x86-64 release executables. Use 1 and 10 threads separately.
Let macOS place workers. On Intel Linux, bind one thread to a P-core.
For ten threads use one CPU per P-core and the four lowest numbered available E-cores.
Record topology and affinity. Never pool hosts or thread counts.

Use AC power and a fixed power mode. Exclude competing builds and encodes.
The runner samples activity at run boundaries and every second during encoding and decoding. It can miss short jobs.
For each input, CRF and thread count, warm each binary and policy with one complete run.
Run four paired rounds. Reverse the order each round. Run the same anchor twice per round to measure A/A noise.
Keep all samples. Report paired medians, both orders, median absolute A/A change and the 95% interval.
Flag thermal throttling, competing work, or median absolute A/A time above 2%.
Flag a shift above 2% between the first and last halves of anchor times.
Repeat an unstable batch once under idle conditions. An unstable repeat cannot qualify.

Time from encoder creation through the last packet after flush and drain.
Include input conversion, analysis, setup, waits, retries and output. Exclude downloads, metric computation and validation.
Measure the first packet from the start. Match submission and receipt by display index for frame latency.
Use nearest-rank p50 and p99 per run. Report frames per second, queue peaks and retry counts.
Measure peak live allocation and process RSS separately. Label profiled runs and exclude them from timing.
Time a fixed release decoder separately through drain at the same thread count with raw output discarded.
For each title, sum median full encode times across the common CRF grid.
Require the candidate/control ratio within 0.98–1.02. Report unmatched curves without a placement claim.

### Quality and decision

Use payload bits divided by display duration. Compare decoded display samples with the source.
Report Y, U and V PSNR from pooled squared error, mean MS-SSIM and mean VMAF where valid.
Use libvmaf 3.2.0 `float_ms_ssim` and the SDR models `vmaf_v0.6.1` for HD and `vmaf_4k_v0.6.1` for UHD.
Flag out-of-domain scores. Inspect text and the worst title of every class side by side at native size, blind to policy.

Start at the manifest CRFs. For each metric, require four distinct points on each curve inside the common quality interval.
Add integer CRF midpoints on both curves at each crossing. Round down.
If overlap is insufficient, extend each end by six CRF units on both curves.
Stop at unit spacing or CRF 1 and 63. Keep all original samples.
Exclude missing, nonfinite or saturated points from that metric and report the reason.
Do not extrapolate, substitute a finite lossless score or discard a missing title.
An incomplete or nonmonotone primary curve blocks a positive decision.
Use the cubic integral of log bitrate over shared quality as in `cargo xtask bd-rate`.
Report each curve, overlap and BD-rate. Use Y-PSNR as primary. Report MS-SSIM in −10 log10(1−score) and VMAF separately.

Average log rate ratios within each title and then equally across titles. Convert back to percent.
Apply the same rule within each class. Report the worst individual result.
Bootstrap paired title groups 10,000 times with replacement, seed 2654.
Within each group resample whole paired rounds together. Use the 2.5 and 97.5 percentiles.
Keep single-title results descriptive. Never treat frames, derivatives or threads as independent titles.

The proposed ceilings against the best fixed control apply separately on each host and thread count.
Allow at most +1% class and +3% title BD-rate. Limit first packet, p99, peak live bytes and RSS increases to 5% each.
Limit decode time growth to 2%. Check resource limits on each input at each CRF using paired medians.
Any visible text loss, conformance failure, nondeterminism or change to legacy packets blocks promotion.
Require strict validation, pinned AVM reconstruction agreement, trace and schedule parity, and full `cargo xtask ci`.
If the paired 95% interval against a legal shuffle includes zero, test the simpler fixed distribution.
Require an upper 95% bound below zero against the best fixed control on both hosts at both thread counts.
Record failure, uncertainty or missing evidence in the issue with the raw report. Keep only independently qualified changes.

### Native training measurements

Run one input, thread count and CRF per directory. The runner accepts only the three training baselines.
Supply clean builds with the same toolchain and repository flags. The runner does not build the binaries.
Set `BIN` to an absolute directory outside the build trees. Store each release before the next build.

```sh
# Base checkout
cargo fast
cp target/release/splot "$BIN/splot-before"
# Candidate checkout
cargo fast
cp target/release/splot "$BIN/splot-after"
cargo fast --features splot-encode/search-observer --target-dir target/search-observer
cp target/search-observer/release/splot "$BIN/splot-probe"
```

Set `BASE` and `HEAD` to full commit IDs. Both candidate builds must use `HEAD` with the observer feature available.
Set `MEDIA` to the prepared input directory. Use the pinned AVM build and libvmaf 3.2.0.

```sh
python3 scripts/auto_baseline.py --case observer --input call --crf 30 --threads 1 \
  --media "$MEDIA" --avmdec "$AVMDEC" --base "$BASE" --head "$HEAD" \
  --before "$BIN/splot-before" --after "$BIN/splot-after" --probe "$BIN/splot-probe" --output target/observer-call-t1-q30
```

Use `--case baseline` for P5, P6, P7 and observe-only P6. Run the full manifest grid at 1 and 10 threads.
Use `--profile` on macOS. Reserve space for the heap and VM history. Use the reported peak and its display resolution.
Use stack totals only for diagnosis. Leave unresolved peaks open. On Linux, report peak live bytes separately from RSS.

The two anchors use the same unmodified release. Process time includes startup, report output and process exit.
The probe also times encoder creation through drain. Its legacy mode supplies stock-policy latencies and retry counts.
The runner links the binaries and input in a temporary directory. It uses the recorded relative arguments there.
It checks packets and plans for each preset. Only the P6 observe runs check repeated search counts.
The runner compares reconstructions with AVM and verifies hashes in a separate encode. Keep failed batches.
`validation.jsonl` links scheduled decodes to encode IDs. It retains each check and the scores from each completed quality check.
Inspect `summary.json` and the raw records. Repeat an unstable batch once with `--repeat 1` in a new directory. Keep both sets.

### Results template

Publish these files for each host. Use one raw row per execution, including warm-ups and failed runs.
Give the reason for every unavailable field. Include no source samples or private machine identifiers.

| File | Required fields |
| --- | --- |
| `run.json` build | Protocol version and hash, split, source and binary SHAs, base and candidate commits, lock hash, compiler, flags, build commands |
| `run.json` host | OS, CPU, cores, memory, process architecture, SIMD, power, affinity, thermal state, AVM and metric versions |
| `samples.jsonl` identity | Run ID, input ID and hash, title, class, policy, seed, graph mode and digest, CRF, threads, repeat, pair, order, exact argument list |
| `samples.jsonl` costs | Wall and CPU ns, frames, payload bits, first packet ns, p50/p99 ns, fps, retries, peak queue, live bytes, RSS bytes, decode ns |
| `samples.jsonl` output | Scores, packet and reconstruction hashes, status |
| `frames.jsonl` | Run ID, generation, display index, submission and packet ns, coding index, attempt, outcome, qindex, role, references, setup and search counts |
| `decision.md` | Raw links, reproduction command, approval, A/A noise, intervals, time match, curves, class means, worst cases, visual findings, correctness results, keep or stop and reasons |

### Internal search report (ENC-CONTEXT-RECEIVE-PACKET)

Build the measurement binary separately. Keep the unmodified release for cost and packet checks.

```sh
cargo test --locked -p splot-encode --features search-observer --lib study::tests
cargo fast --features splot-encode/search-observer --target-dir target/search-observer
SPLOT_SEARCH_REPORT=observe target/search-observer/release/splot encode target/auto/call.y4m --threads 1 --preset 6 --crf 30 --limit 65 -o target/auto/observed.ivf 2>target/auto/events.jsonl
```

Only this build reads `SPLOT_SEARCH_REPORT`. The probes preserve encoder decisions. Request block traces separately.
Use `legacy` for timing and plans, or `observe` for all counters. Use `candidate`, `screen`, `motion` or `budget` for one group.

For bitstream checks alone, unset `SPLOT_SEARCH_REPORT`. A requested report must reach standard error.
After output completion, the observer checks the staged counts. It accepts up to 4096 inputs and 4096 coding attempts.
Excess counts prevent reporting. A report failure returns an error but leaves the finished stream intact. Reject incomplete reports.
The run clock covers encoder creation, input, output and drain. It excludes report serialization.
With `--two-pass`, the clock excludes the first pass. Use an external timer for both passes.
The peak queue counts submissions without a returned packet. Packets from one `reconfigure` call share one receipt time.
Match sources by generation and display index. A nonnegative `show_slot` identifies show-existing output.
Match attempts by generation, coding index and retry. Only `recoded` or `tip` replaces the normal tree. A final retry can commit.
`primary_slot` identifies the planned reference slot (−1 if absent). The frame can still start with default CDFs.
Charge each attempt, including hidden frames. Count only `Committed` as output blocks.

Run fractions cover staged inter, multiple choices, palette eligibility, motion and fresh search. Count fresh searches, cache hits, saved choices and successful merges. Include chroma-only leaves and discarded partitions.
Use `CapacityBlocks` to find full lists with proposals left. Check each alternative for legality.
The `screen` field records frame permission. With `integer_mv` on, `screen` can be true even when `palette` is false.
Setup time includes motion search construction and the block vector index. The inter hash index (`hash_index`) requires both `palette` and `fsc`.

Choice arrays use intra, palette, IntraBC, near, new, global, compound, skip and warp order.
For staged search (`fast_md = 1`), `Generated` counts proposals. `Preselection` counts removals by class ranking or an exact early match.
`InterPriceSkipped` counts the subset of `Preselection` where SATD rules out an inter proposal before the mode rate calculation.
`Shortlisted` counts retained choices. `Tried` counts fresh RD trials, including extra transform splits.
`Reused` counts successful cached evaluations. `ReuseUnsupported` counts rejected cached choices before a fresh search.
`fast_partition` gives the level for the frame. `BoundReuse` counts leaves that reuse a choice after an earlier search reached its cost limit.
`Merged` counts leaves that use a choice from a smaller block. Only `observe` and `budget` report the individual trials and fallbacks.
`MergeScored` and `MergeUnsupported` count trials. If none succeeds, `MergeFallback` counts the return to normal leaf evaluation.
`Scored` excludes unsupported trials and other errors (`CodingFailure`). Untried choices have no measured loss.
`Selected` counts search winners. `Written` counts syntax after leaf refinement and before replacement.
For `fast_md = 0`, separate `EstimateTrial`, `DeadzoneTrial` and `FullTrial` from `SkipTrial` and `SkipExit`.
Charge the extra searches in `refinement` separately. `Refined` counts leaves and `Changed` counts changes to the partition winner.
`RankInput` covers the old choice, the staged list and transform splits. Check `RankUnsupported`, `RankPruned`, `RankEqual` and `RecodeTrial`.
`PaletteSearch` counts color scans. `IbcSearch` counts block vector searches. Both include attempts that return no candidate.
`MotionSearch` includes unsuccessful TIP NEWMV searches. `MotionCached` counts hits.
`WarpBlocked` counts calls without a legal warp option. `WarpSearch` counts searches that reach model scoring.
`WarpScored` includes scores that reuse a prediction. `WarpPredictions` counts fresh predictions. `WarpUnsupported` counts trials that return `Unsupported`.
`WarpReturned` counts staged searches whose first proposal has a usable luma SATD. Full search counts any nonempty result.
Search arrays cover only palette and IntraBC in `screen` and only inter choices in `motion`. Other entries show zero without measurement.
Missing counters mean zero only within the selected group. `Written`, `Committed` and `Replaced` include every choice category.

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
