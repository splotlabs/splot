<!-- SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 -->
<!-- SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> -->

# Offline temporal diagnostics for Splot #3208

These scripts read completed experiments. They do not execute an encoder, decoder or scorer. On the research branch place `temporal/` under `research/av2-vbr/` beside `campaign.py`, `measure.py`, `traces.py` and `tables.py`. In a development checkout the same four helpers may instead live together in `../bench/`. The scripts prefer the parent when it contains `campaign.py`. No `PYTHONPATH` changes are needed. Use Python 3.10+ and the same NumPy and SciPy environment as the benchmark tools. No changes to required CI.

**Decision for these development trials — no-go for release.** Every tested uniform or blended ledger arm loses over 0.5 dB in Bayshore’s last second at very close payload. Estimated matches require new measured points. We have no complete exact-rate ladder with the required timing and qualification evidence. See [findings and limitations](FINDINGS.md), [individual points](results/points.csv), [measured pairs](results/measured.csv), [interpolated pairs](results/common.csv) and [coverage](results/coverage.csv).

## Sources and flags

Use the [frozen protocol](https://github.com/splotlabs/splot/issues/3209#issuecomment-8154941829) and [development sources](https://github.com/splotlabs/splot/tree/7da61029e57086bd867cec32da7ffcefcf49b5da/research/two-pass-vbr). Check the ZIP SHA-256 `90ebb0daf36be109d73c83f5e2b82ba76001d9261ba7d8e6d666af85fba11933` and each row’s `input_sha256`. Use the 2026-12-28 stock build for XPSNR throughout. Its executable SHA-256 is `652995c60f80fc9f89bce9de602060b02ccbecb29e2f9be140d6ba6559f71fd4`, recorded separately in the legacy receipts. The independent AVM decoder source is `01803db6afa5a0616702a3814fc5934ab9e99adf`.

| Receipt directory | Source revision | Trial-specific controls |
|---|---|---|
| `audit`, `audit-stress`, `oldaq`, Splot smoke | [abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a](https://github.com/splotlabs/splot/commit/abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a) | Stock defaults. Only `oldaq` adds `--preset-set ssim_aq=25`. |
| `obsv1` | [346c2e224d058fa0af52e7727f020e13a0f936bc](https://github.com/splotlabs/splot/commit/346c2e224d058fa0af52e7727f020e13a0f936bc) | Trace with default policies |
| `aligned` | [cebb50ab473641c95684188f98cf48beefa2afd9](https://github.com/splotlabs/splot/commit/cebb50ab473641c95684188f98cf48beefa2afd9) | `SPLOT_RND_PLAN=aligned` |
| `w0` to `w4` | [d5ac56d682b15ff085073ba62f77cfe7b5ec2671](https://github.com/splotlabs/splot/commit/d5ac56d682b15ff085073ba62f77cfe7b5ec2671) | `SPLOT_RND_PLAN=aligned SPLOT_RND_ALLOC=book SPLOT_RND_WEIGHTS=N` for N from 0 to 4 |
| `start-guard`, `start-step` | [52bf8292658a98cabbca0b2f391bc6d1d04f47e9](https://github.com/splotlabs/splot/commit/52bf8292658a98cabbca0b2f391bc6d1d04f47e9) | `SPLOT_RND_ALLOC=book` with `SPLOT_RND_OPEN=guard` or `SPLOT_RND_OPEN=step` |
| SVT smoke | [3864e443b70b4669d591078865617641ad4833c3](https://github.com/AOMediaCodec/SVT-AV2/commit/3864e443b70b4669d591078865617641ad4833c3) | [Build, pass verification and settings](https://github.com/splotlabs/splot/issues/3221#issuecomment-8155569375) |

Splot campaign points use `encode INPUT -o out.ivf --bitrate RATE --preset P --keyint K --threads T --progress off --content MODE` and add `--two-pass` for the two-pass arms. The smoke uses progress on and logical CPU 1. Read rate in decimal kb/s, preset, key interval, actual key positions, threads, pass count and content from each [point](results/points.csv). The `settings` array holds research environment overrides, extra arguments, fixed-key selection, analysis preset, parallelism and tuning overrides. Empty fields can mean unavailable, including for older receipts.

Only the research builds use `SPLOT_OBSERVE` set to the trace CSV path and the listed `SPLOT_RND_*` environment variables. Build stock with `cargo build --release --locked -p splot-cli`. The prototype encoder and CLI were compiled separately with Rust 1.100.1, cached dependencies and `-C opt-level=1 -C codegen-units=128 -C target-cpu=x86-64-v3 -C lto=off -C panic=abort`. Their CPU and wall times cannot support performance claims. Verify campaign executables by the full `exe_sha256` in the point table.

## Reproduction

Set `RUNS` to the directory containing the experiments. Use fresh output directories outside it. Run from the directory containing this file.

```sh
export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1
python3 -B test_temporal.py
python3 -B compare_temporal.py camera "$RUNS/audit" "$RUNS/audit" --anchor-passes 1
python3 -B compare_temporal.py blend "$RUNS/obsv1" "$RUNS/w4" \
  --sources Bayshore FourPeople --targets 500 --anchor-preset 8 --test-preset 8
python3 -B compare_temporal.py opening "$RUNS/audit-stress" "$RUNS/start-guard" \
  --sources hold moving --content auto --threads 1 --targets 48 96 192 384 \
  --anchor-preset 8 --test-preset 8
python3 -B development.py "$RUNS" replay
for file in points measured common coverage; do
  cmp "results/$file.csv" "replay/$file.csv" || exit 1
done
```

The full replay needs the original experiment folders for all twenty study selections in [development.py](development.py). The published CSVs alone suffice for inspecting the findings. Raw media, traces and console logs stay out of Git. The development command exports four combined CSVs with a study column. The loop checks a replay of the archived inputs against the published summaries. Read each study separately. The same receipt can occur in more than one study. For a different pair use `compare_temporal.py` directly. Both arms default to Splot two-pass. Select each engine, pass count and preset explicitly when they differ. `--allow-extra-delta` is for an intentional CLI ablation, recorded in the settings column.

* Campaign inputs are `RUN/point/scored.json` plus the original point files. The loader checks the encoded receipt and logs, completed validation and scoring, the IVF hash, packet boundaries, cadence, payload sizes, displayed count and ordered frame scores. A trace must reconcile both passes to the final payload before reporting retries. Missing trace evidence leaves retries unknown. The campaign supplied the original input and decode hashes. This script relies on those earlier checks.
* Legacy inputs are `RUNS/audit/payload.json` or `RUNS/audit-stress/payload.json`, with `RUNS/verified.csv` and `RUNS/stock/*/{id}.ivf` and `.csv`. These CLI frame scores carry four-decimal precision. The loader restores display order by unique PTS and checks mean root error against the saved decoded video result. Rate and packet statistics always come from IVF payload lengths.
* Provide `--targets` and `--sources` to require planned cells. Otherwise the scope is the union observed in the two folders. A pending point, ambiguous reuse or corrupt receipt stops that run. Use the presence of `selection.json` to confirm that an individual run finished. Matched settings include input digest, dimensions, cadence, depth, range, display count, key interval, actual key positions, timing structure through recorded CLI options, and thread budget. Review the build, experiment, pass evidence, enabled tools, effective prediction structure and available timing evidence separately.

## Read the evidence

[points.csv](results/points.csv) contains signed payload error and the first packet count exceeding the exact rational title budget. Prefix percentages use that same budget. `frontload_pct` is the maximum positive lead above a uniform time-proportional budget, as a percentage of the whole title budget. A positive lead alone does not establish a defect. The peak and p95 include all bytes in each IVF payload, including hidden and display-only data. Packet intervals in display windows are available only for one sequential packet per display. When a key is inside the last window the pre-key, key and post-key columns partition that window. The key packet may include additional data.

[measured.csv](results/measured.csv) compares the same nominal target, with exact equality checked in integer payload bits. The `near` category means within ±1% of anchor delivered bits by default, configurable via `--near-pct`. This descriptive tolerance confers no qualification. `different` retains unmatched rates and suppresses quality deltas. Extra pairs from different targets within tolerance carry `cross-exact` or `cross-near` and are excluded from same-target coverage. Invalid pairs retain a reason.

[common.csv](results/common.csv) is exclusively interpolation. At each measured payload knot in the common interval, interpolate the other side linearly in log payload between adjacent samples. When both sides measured a knot, the pair stays in the measured file. Require complete paired ladders with at least four increasing points, stable keys, valid delivered rates and the frozen common-quality coverage check. No extrapolation. This is diagnostic work. A point close to a guard requires a measured retarget before any decision. P95 jumps and packet statistics use their measured scalar endpoints. Reconstructing an artificial sequence first could smooth away instability. Compare `delta_worst_s_y` (interpolate the minima) with `min_of_windows_delta_y` (minimize after interpolating each window). A guard reversal sets `window_order_conflict`. Recodes and frame samples are never synthesized.

A new run also emits an unbundled `windows.csv` for each study. It contains aligned, zero-based, half-open intervals. Use `min(frames, ceil(fps))` frames at stride one. The y scores are arithmetic means of frame XPSNR-Y. All deltas are test minus anchor. `min_window_delta_y` finds the largest local loss at the same time. `delta_worst_s_y` compares each side's own worst second, which can occur at different times. `delta_p95_jump_y` is the difference of nearest-rank p95 absolute frame-to-frame changes. `paired_p95_jump_delta_y` instead takes the p95 of paired differences. Missing or nonfinite samples leave affected windows blank. Never fill them with a cap or report full-clip temporal scores from just the finite portion.

[coverage.csv](results/coverage.csv) separates exact, near and interpolated coverage, valid windows, and losses over 0.5 dB at equal timestamps. `full_exact_coverage` requires all selected targets at exact payload, valid temporal windows and an eligible ladder. Signals check loss above 0.5 dB for worst or last second, p95 jump increase above 0.5 dB, packet p95 or peak above 1.20×, over three extra encodes on any final-pass frame, and higher final-pass retry totals when both are observed. Unknown recodes preclude an equal-recode claim. The output is not a matched-time comparison or release verdict. Interpret values within 0.0001 dB of a guard using full-precision scores where available.
