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
