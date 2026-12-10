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

List the executable cases, then run one family on the host. The encoder example builds only its test executable.

```sh
python3 scripts/kernel-suite.py list --suite splot_encode --case diff_mask --binaries
python3 scripts/kernel-suite.py smoke --suite splot_encode --case diff_mask
```

For A/B, build the same fixture in release mode at both revisions. Copy the baseline executable printed by `--binaries` to `$BEFORE` before rebuilding. Copy the candidate to a different file, `$AFTER`. On Linux, select an available core and interleave a second baseline to measure noise:

```sh
taskset -c "$CPU" python3 scripts/compare-kernels.py "$BEFORE" "$AFTER" \
  --test encoder_kernel_timings --case encode/8/diff_mask/256/simd \
  --cpu-time --calls 2000000 --pairs 6 --control
```

The runner subtracts scheduled CPU time for N calls from 2N calls. Increase N if the difference is below 100 ms. Report the paired change alongside the A/A range. Use `screen` for fast candidate selection and run the family's scalar parity tests before claiming a gain.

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
