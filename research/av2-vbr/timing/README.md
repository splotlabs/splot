<!-- SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 -->
<!-- SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> -->

# Paired AV2 timing for #3221–25

Start with the [native handoff](NATIVE.md) for the #3222 entry decision, build pins, architecture checks, development reproductions and owner-only metric policy. No target-host result is implied by these instructions.

This offline harness uses Python 3.11+ and the neighboring `campaign.py`, `measure.py`, `report.py` and [qualification](../qualification/README.md) modules. All measurements require a native executable, Y4M input and the quality campaign's verified outputs. Run in this directory.

```sh
python3 -m unittest discover -s . -v
```

Tests use synthetic records with an in-memory substitute for the encoder. No performance numbers come from these fixtures.

## Lock inputs and builds

Follow the [frozen protocol](https://github.com/splotlabs/splot/issues/3209#issuecomment-8154941829). Build each clean Splot checkout with the same Rust 1.100.1, checked-in flags and `cargo build --release --locked -p splot-cli`. Use the protocol's stock scorer for both sides, the pinned AVM decoder and the shared frame scorer. Record each competitor's exact build and actual settings, including SVT's parallelism level.

A host-local recipe is a campaign JSON file with additional fields. Store approved files outside the source tree. Each `points` entry needs a stable `class`, `setting`, `title_id`, `split`, source SHA-256 and the encoder arguments accepted by `campaign.py`. Use a unique setting name per configuration across rates and titles. Every point must occur in `pairs`. Here is a runnable **development** recipe generator for the two Splot controls using the archived 8-bit moving input. Set `STOCK` to the clean stock checkout, `LAB` to the extracted lab, `FRAME_SCORE` to the frame scorer, `SPLOT_AVM_DECODER` to the pinned AVM binary and `RUN` to a new local directory. Export these five variables.

```sh
mkdir -p "$RUN"
python3 - <<'PY'
from pathlib import Path
import os
from native import campaign, digest
stock = Path(os.environ["STOCK"]).resolve()
splot = str(stock / "target/release/splot")
source = Path(os.environ["LAB"]).resolve() / "data/inputs/moving.y4m"
tools = dict(splot=splot, frame_score=os.environ["FRAME_SCORE"], avmdec=os.environ["SPLOT_AVM_DECODER"])
build = dict(revision="abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a", checkout=str(stock),
             binary_sha256=digest(splot), build_command="cargo build --release --locked -p splot-cli",
             toolchain="Rust 1.100.1", target_flags="repository default")
recipe = dict(mode="development", tools=tools, builds={splot:build}, points={}, pairs=[],
              tool_hashes={("scorer" if k == "splot" else k) + "_sha256":digest(v)
                           for k,v in tools.items()})
for rate in (48,96,192,384):
    pair = []
    for passes in (2,1):
        name = f"stock-{passes}-{rate}"
        pair.append(name)
        recipe["points"][name] = {
            "class":"synthetic", "setting":f"stock-p8-{passes}", "title_id":"moving",
            "source":str(source), "split":"dev", "engine":"splot", "binary":splot,
            "input_sha256":"3a0bc06c84529a6510aee19caffe3dae2dc98302bd7abc79a4fb0fae889b437f",
            "passes":passes, "preset":8, "keyint":120, "target_kbps":rate, "timeout":1800}
    recipe["pairs"].append(pair)
campaign.write_json(Path(os.environ["RUN"]) / "development.json", recipe)
PY
```

## Lock the native workload

A development smoke plan does not qualify a host. Require the #3222 freeze first. A `no-go` recipe stops before opening inputs. Set `mode` to `frozen` only after a go decision. Follow the [staging instructions](../qualification/README.md) to review the 41-title manifest and produce a local `staging.json` on each host. Keep rights information, private paths, raw logs and identifying details off public branches.

Use a host-local recipe with the same `builds`, `tools` and `tool_hashes` fields as above. Include every selected Splot build, the fixed stock scorer and supported competitors. Add the [pinned AVM decoder](NATIVE.md#build-and-pin-the-tools) to `builds` under the executable named by `tools.avmdec`. For the compact recipe, replace `points` and `pairs` with `settings` and `comparisons`.

| Field | Value |
|---|---|
| `base_sha`, `candidate_sha` | Exact published stock and approved candidate revisions |
| `sealed_file`, `sealed_sha256` | Absolute private manifest path and reviewed SHA-256 from the freeze |
| `staging_file`, `media_root` | Absolute local verification receipt and read-only staging root |
| `settings` | Map each setting label to the approved `engine`, `binary`, `passes`, `preset`, `keyint` and any other campaign arguments. Use identical binary names within `settings` and `builds` |
| `comparisons` | Ordered pairs of labels, anchor first. Include stock two-pass vs candidate and stock one-pass vs candidate. Compare the candidate and approved rivals explicitly |
| `midpoints_for` | Optional list of approved title IDs for the geometric midpoint grid |
| `suite_sha256` | Cross-host lock from the reviewed metadata and settings |

The helper fills every prescribed target, metadata field and staging path from the sealed register. All five classes, both bit depths and the main, short and long suites remain identifiable in output. The mandatory comparisons keep the candidate on side B. A missing rival, unmatched time, absent diagnostic or incomplete grid precludes a leadership claim. Use settings selected on development data. Do not select presets on sealed titles.

The release owner can calculate the cross-host lock from approved metadata before opening the media. Set `FROZEN_RECIPE` to the host-local recipe path and publish the independently reviewed hash in #3222. Include that value as `suite_sha256` in both host recipes. The lock covers the original manifest digest, source revisions, measurement scripts, scorer source and build script, settings, input hashes, point parameters and pair order. Host paths, placement, timeouts and progress logging are excluded.

```sh
python3 - "$FROZEN_RECIPE" <<'PYLOCK'
from pathlib import Path
import sys
import frozen, native
recipe = frozen.expand(native.load(Path(sys.argv[1])))
print(native.suite_digest(recipe, recipe["points"]))
PYLOCK
```

At setup, an incomplete staging receipt, changed title, unapproved rate, reversed primary comparison or changed lock stops the run before scoring. The test suite exercises the same expansion on generated metadata. Export `SPLOT_BASE` as in the staging instructions to include the stock catalogue checks in those tests.

## Build diagnostic binaries separately

Use one fresh, clean, recursive Splot checkout per revision alongside the untouched release builds. Set `PROBE_TREE` to that checkout and `BASELINE` to the clean release executable. Pin `REVISION` to the full 40-character commit for that executable. Keep the patch, binary and receipts outside the clean release tree. Use the same toolchain, profile and target flags. Do not push this experimental branch.

```sh
set -eu
PROBE_BASE="$RUN/probe-$REVISION"
git -C "$PROBE_TREE" fetch --no-tags origin main
git -C "$PROBE_TREE" switch -c "experiment/latency-$REVISION" "$REVISION"
python3 instrument.py patch "$PROBE_TREE" "$PROBE_BASE" --revision "$REVISION"
(cd "$PROBE_TREE" && cargo build --release --locked -p splot-cli)
python3 instrument.py bind "$PROBE_BASE" --baseline "$BASELINE" \
    --probe "$PROBE_TREE/target/release/splot" \
    --build-command 'cargo build --release --locked -p splot-cli'
```

For a frozen run repeat the commands with the candidate checkout, clean candidate release, revision and `PROBE_CANDIDATE` destination. Keep the first `PROBE_BASE` path. The probe binary is for diagnostics only. A timing campaign can run without probes by leaving both shell variables unset. Its missing measurements remain explicit.

## Run one job at a time

Start in a clean shell with default SIMD. Remove any `SPLOT_OBSERVE`, `SPLOT_RND_*` or forced `SPLOT_SIMD` values from earlier research work. The runner rejects traced points, command overrides and mismatched prediction structures. Keep each arm's code and supported flags explicit.

Connect AC power, stop competing work and check power and cooling policy. On Linux expose the hybrid CPU masks, SMT siblings, governor, RAPL limits, core temperatures and throttle counters through sysfs. On macOS use native arm64 and the standard scheduler. Use a fresh output directory for every run. Setup prints the suite and plan hashes. Check the printed plan digest against the reviewed host-local lock before launching the timing runner.

```sh
set -eu
CAMPAIGN=$(python3 -c 'from native import campaign; print(campaign.__file__)')
run_splot_pairing() {
    recipe=$1
    profile=$2
    budget=$3
    folder=$4
    python3 setup_plan.py "$recipe" "$profile" "$budget" "$folder"
    hash=$(python3 -c 'from native import digest; import sys; print(digest(sys.argv[1]))' "$folder/plan.json")
    python3 "$CAMPAIGN" "$folder/campaign.json" "$folder/scores"
    if [ -n "${PROBE_BASE:-}" ]; then
        set -- --binding "$PROBE_BASE"
        if [ -n "${PROBE_CANDIDATE:-}" ]; then
            set -- "$@" --binding "$PROBE_CANDIDATE"
        fi
        python3 latency.py "$folder/scores" --plan-dir "$folder" --plan-sha256 "$hash" "$@"
        python3 latency.py "$folder/scores" --plan-dir "$folder" --plan-sha256 "$hash" --audit
    fi
    python3 native.py "$folder/plan.json" "$folder/campaign.json" "$folder/scores" "$folder/preflight" --plan-sha256 "$hash" --check-only
    python3 native.py "$folder/plan.json" "$folder/campaign.json" "$folder/scores" "$folder/timed" --plan-sha256 "$hash"
    python3 audit.py "$folder/timed"
}
run_splot_pairing "$RUN/development.json" development 1T "$RUN/dev-1T"
```

Use the function above separately on the two target machines after a go decision. Set `FROZEN_RECIPE` to that host's reviewed file. Use the same suite digest on both machines. Avoid invoking the development run again.

```sh
# Apple M2 Max, native macOS
for budget in 1T 4T; do
    run_splot_pairing "$FROZEN_RECIPE" apple "$budget" "$RUN/apple-$budget"
done
# Intel Core i7-12700H, native Linux
for budget in 1T 4T all; do
    run_splot_pairing "$FROZEN_RECIPE" intel "$budget" "$RUN/intel-$budget"
done
```

Linux pins both sides to the same sorted P-cores, one logical sibling per core. The whole-CPU diagnostic uses all online logical CPUs and includes SMT and efficiency cores. Apple records the P/E mix, scheduler, power and thermal output. No hard Apple affinity is claimed. SVT's `--lp` is a parallelism level. Without a verified resource cap it cannot establish a fixed-budget comparison. Missing telemetry, emulation, changing limits, dissimilar hardware and background load need explicit review. System snapshots bracket each encode and can miss transient events. Keep vendor logs with the receipts.

## Inspect diagnostic runs

For one existing development score, the following commands preflight, measure and replay the result. `POINT` is the directory containing the untraced `requested.json`, `scored.json`, process receipts, logs and canonical `out.ivf`. Preflight works without a binding if only the score needs checking. Quiet development scores retain the exact arguments and require traced repetitions to establish the analysis count and boundary. The formal paired run separately requires both pass logs from scoring. Frozen and calibration inputs require the locked plan interface above. Use `--point NAME` with that interface for a specific Splot point.

```sh
python3 latency.py "$POINT" --binding "$PROBE_BASE" --check-only
python3 latency.py "$POINT" --binding "$PROBE_BASE"
python3 latency.py "$POINT" --audit
```

The wrapper uses the scored command with the probe executable and progress off. Every run must reproduce the archived IVF hash. The parser checks packet count, timestamp and length against independent IVF framing. Keep `driver.patch`, `source.json`, `binding.json`, `latency.raw/` and `latency.json`. A failure leaves raw evidence without a success receipt. The runner refuses to replace existing trials.

The probe reserves up to 65,536 packet records, approximately 2 MiB on the target machines. Longer clips require separate diagnostic planning. It stores monotonic instants in memory immediately after the buffered IVF writer accepts each packet. Disk visibility can occur later. CSV output starts only after final publication. The runtime SIMD label describes the selected encoder backend. Individual kernels may use a narrower path. The analysis endpoint follows successful first-pass completion. The split immediately before final encoder creation includes any input rewind and header checks. An internal clock starts at driver entry and epoch samples connect it to the external process launch. The enclosing interval minus child wall time bounds launch uncertainty. Compare `clock_drift_s` with the interval before drawing millisecond-level conclusions.

The first-packet interval includes process startup and all analysis work. The separate `encode_to_first_packet_s` starts at the split for two-pass runs. The packet p99 uses consecutive packet completions and excludes startup. Drain spans the final flush call through publication. Separate fields report flush to EOS, writer finish and publication. Phase wall time ends before CSV output, while diagnostic process totals include it. Cumulative process CPU is sampled at the split and publication via Linux `/proc/self/stat` ticks or macOS `/bin/ps`. CPU estimates can be coarse or unavailable. The split probe itself is timed and charged to phase two. Its cost and CPU precision are reported separately.

Each point uses one discarded warm-up and three measured trials. Report the median of each diagnostic and maximum relative deviation from that median. A deviation above 3% is a review gap. Keep per-run clocks, host conditions and measurements. Diagnostics do not determine matched time or peak memory. AVM and NYAV2 expose separate process boundaries in the timed `process_medians` array. The combined SVT process provides no such split. Rival packet latency and runtime SIMD need separate evidence.

## Read the evidence

Preflight checks the actual score command and worker placement, frame order, AVM packet byte counts, complete IVF records and successful validation, decoding and scoring exits. It recomputes 6:1:1 weighting, decoded frame variability, nearest-rank p95 jumps and worst and final one-second means from the frame CSV. The independent calculation uses prefix sums. Keep `packets.json`, `reference.csv`, `scores.stdout` and every process receipt with each score.

Each comparison runs A/A first. A successful phase has a separate warm-up on each side followed by A/B, B/A, A/B, B/A. Trials run serially in new directories. Reject a batch if either A/A wall or CPU shows more than 3% absolute drift between medians or median absolute paired drift. Throttling, power loss and policy drift quarantine the batch. At most two additional complete batches run. A failed process or a changed output blocks that comparison. All attempts and process logs remain available. Duplicate timed streams are discarded only after their digest matches the archived, independently decoded stream.

Timing uses `campaign.run` from process creation through exit. For separate passes sum wall and user plus system CPU over both processes, including input, output, stats reads and writes, flush and exit. `wait4` accounts for reaped descendants. Peak KiB is the maximum reported process high-water mark, normalized from bytes on macOS, with no sum of simultaneous child RSS. Throughput divides displayed frames by median wall time. Decoder wall and CPU refer to the independent AVM decode from the quality run with Y4M and frame-stat I/O. Decoding, scoring, tracing and progress displays stay outside timed encodes.

Optional `scores/POINT/latency.json` must match `input_sha256`, `ivf_sha256`, `exe_sha256`, `frames`, `packets`, `threads` and `passes` in `scored.json`. Include `runtime_simd`, `latency_source` (`encoder-events` or `externally observed writes`), any separate `instrumented_exe_sha256`, `first_packet_s`, `p99_packet_interval_s`, `drain_s`, `pass1_wall_s`, `pass1_cpu_s`, `pass2_wall_s`, `pass2_cpu_s`. For one pass, the two pass-1 fields are zero and pass 2 denotes the sole encode. Omit unavailable values. Use seconds from process start to first complete packet, nearest-rank p99 between completed packets, and flush to drained output. Compare the same observation method. Unknown diagnostics remain explicit gaps.

Archive `request.json`, `verified.json`, every `trial.json`, stderr, process JSON, attempt and pair receipts, `summary.json`, and the scoring directories. `audit.py` independently recomputes accepted medians and cost matches from per-process JSON. Timing eligibility requires both ratios of medians and median paired ratios within ±5% for both wall and CPU at **every** target. Fronts report measured alternatives only. Minimize wall, CPU, payload rate and absolute error while maximizing XPSNR-Y, weighted XPSNR and worst-second Y. Exact ties use the lexicographically first point. The separate quality screen requires at least the anchor's three quality values at no greater achieved rate. Unmatched and blocked pairs remain visible.

A clean timing receipt alone cannot establish leadership. Pass matched rows to the common `report.py` analysis for BD-rate, interpolation sensitivity, title-level uncertainty and additional points. Review throughput, class losses, failed comparisons, 1.10× latency and 1.02× RSS guards, rate errors, burst, recode counts and independent diagnostics. The `at_observed_rates` field flags worst or last-second losses above 0.5 dB, p95 jumps worsening above 0.5 dB and peak or p95 packet ratios above 1.20×. Different achieved rates require a delivered-rate match for these guards. Check repeated and cross-thread hashes for the same title, setting and rate. Independently decode any cross-platform variation. Never pool hosts or use the whole-CPU diagnostic as a substitute for the fixed budgets.

Use the [temporal replay](../temporal/README.md) to distinguish exact measured windows, near observations and rate interpolation. Keep unmatched windows and any unobserved recode counts visible. A near rate or interpolated score cannot clear a measured guard.

After copying the five timed result directories into one evidence folder, run the cross-host audit. The check rejects an incomplete native set, changed workloads, incorrect CPU budgets, altered job commands or process costs, environmental drift, reordered trials and within-host Splot hash differences. It reports cross-host and rival hash differences for investigation. This is a receipt check. A release decision still requires the separate quality and performance gates.

```sh
python3 audit.py --native-set "$RUN/apple-1T/timed" "$RUN/apple-4T/timed" \
    "$RUN/intel-1T/timed" "$RUN/intel-4T/timed" "$RUN/intel-all/timed"
```
