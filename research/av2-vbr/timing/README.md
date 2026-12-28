# Paired AV2 timing for #3221–25

This offline harness uses Python 3.11+ and the neighboring `campaign.py` and `measure.py` modules. All measurements require a native executable, Y4M input and the quality campaign's verified outputs. Run in this directory.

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

A development smoke plan does not qualify a host. For qualification, require the #3222 freeze first. A `no-go` recipe stops before opening inputs. Set `mode` to `frozen` only after a go decision. Supply the published `base_sha`, `candidate_sha` and `suite_sha256`, both Splot revisions, the selected one-pass controls, approved rivals and all `holdout` points. Predeclare all pairs, source metadata, hashes and settings. Keep the 2 s challenge, 30 s set and long title distinct. Before consuming any holdouts the release owner can calculate the cross-host lock from approved metadata with `native.suite_digest(recipe, recipe["points"])`. It includes input hashes, point parameters, revisions and pair order. Host paths, worker placement, timeouts and progress logging are excluded. Both hosts must use that published lock. Changing the title selection or settings after evaluation invalidates the run.

## Run one job at a time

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
    # Collect optional latency sidecars here, separately from the timed processes.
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

## Read the evidence

Each comparison runs A/A first. A successful phase has a separate warm-up on each side and then AB, BA, AB, BA. Trials run serially in new directories. Reject a batch if either A/A wall or CPU shows more than 3% absolute drift between medians or median absolute paired drift. Throttling, power loss and policy drift quarantine the batch. At most two additional complete batches run. A failed process or a changed output blocks that comparison. All attempts and process logs remain available. Duplicate timed streams are discarded only after their digest matches the archived, independently decoded stream.

Timing uses `campaign.run` from process creation through exit. For separate passes sum wall and user plus system CPU over both processes, including input, output, stats reads and writes, flush and exit. `wait4` accounts for reaped descendants. Peak KiB is the maximum reported process high-water mark, normalized from bytes on macOS, with no sum of simultaneous child RSS. Throughput divides displayed frames by median wall time. Decoder wall and CPU refer to the independent AVM decode from the quality run with Y4M and frame-stat I/O. Decoding, scoring, tracing and progress displays stay outside timed encodes.

Optional `scores/POINT/latency.json` must match `input_sha256`, `ivf_sha256`, `exe_sha256`, `frames`, `packets`, `threads` and `passes` in `scored.json`. Include `runtime_simd`, `latency_source` (`encoder-events` or `externally observed writes`), any separate `instrumented_exe_sha256`, `first_packet_s`, `p99_packet_interval_s`, `drain_s`, `pass1_wall_s`, `pass1_cpu_s`, `pass2_wall_s`, `pass2_cpu_s`. For one pass, the two pass-1 fields are zero and pass 2 denotes the sole encode. Omit unavailable values. Use seconds from process start to first complete packet, nearest-rank p99 between completed packets, and flush to drained output. Compare the same observation method. Unknown diagnostics remain explicit gaps.

Archive `request.json`, `verified.json`, every `trial.json`, stderr, process JSON, attempt and pair receipts, `summary.json`, and the scoring directories. `audit.py` independently recomputes accepted medians and cost matches from per-process JSON. Timing eligibility requires both ratios of medians and median paired ratios within ±5% for both wall and CPU at **every** target. Fronts report measured alternatives only. Minimize wall, CPU, payload rate and absolute error while maximizing XPSNR-Y, weighted XPSNR and worst-second Y. Exact ties use the lexicographically first point. The separate quality screen requires at least the anchor's three quality values at no greater achieved rate. Unmatched and blocked pairs remain visible.

A clean timing receipt alone cannot establish leadership. Pass matched rows to the common `report.py` analysis for BD-rate, interpolation sensitivity, title-level uncertainty and additional points. Review throughput, class losses, failed comparisons, 1.10× latency and 1.02× RSS guards, rate errors, burst, recode counts and independent diagnostics. Check repeated and cross-thread hashes for the same title, setting and rate. Independently decode any cross-platform variation. Never pool hosts or use the whole-CPU diagnostic as a substitute for the fixed budgets.

After copying the five timed result directories into one evidence folder, run the cross-host audit. The check rejects an incomplete native set, changed workloads and within-host Splot hash differences. It reports cross-host and rival hash differences for investigation. This is a receipt check. A release decision still requires the separate quality and performance gates.

```sh
python3 audit.py --native-set "$RUN/apple-1T/timed" "$RUN/apple-4T/timed" \
    "$RUN/intel-1T/timed" "$RUN/intel-4T/timed" "$RUN/intel-all/timed"
```
