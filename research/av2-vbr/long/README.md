<!-- SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 -->
<!-- SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> -->

# Legacy VBR controls for #3215

Follow the [frozen protocol](https://github.com/splotlabs/splot/issues/3209#issuecomment-8154941829).
This is a development panel. Its clips are all excluded from sealed qualification.
Each job uses one encoder thread, automatic content, default AQ, and independent
decoding and scoring. Diagnostic runs collect stats and progress, so their times
cannot establish a speed comparison.

## Audit before running

Use Python 3.11 or newer from `research/av2-vbr/long` in the published tree or
`/workspace/experiments/long` on this cloud machine. The runner imports `pilot`,
`campaign`, `measure` and `report` from the parent directory when it contains
`campaign.py`. In the cloud layout these modules live in the sibling `bench`
directory. The runner has no network operations. Keep media and results outside
Git. On this cloud machine the paths below match the defaults.

```bash
set -euo pipefail
export PATH="/workspace/bin:$HOME/.cargo/bin:$PATH"
export PYTHONDONTWRITEBYTECODE=1
ROOT=/workspace/runs/legacy
python3 -m unittest -v test_legacy
python3 legacy.py --check-only --root "$ROOT" \
    --stock /workspace/runs/stock --inputs /workspace/inputs > /tmp/legacy-audit.json
```

With no operation specified, the runner only audits. The audit reads registered
files, checks digests and complete Y4M framing, reruns the deterministic screen
generator in memory, and examines existing receipts. It launches no processes
and creates no cache. Each input is `exact`, `missing` or `invalid`. Exactness refers to the current
registered variant. The originating Johnny and Wikipedia reports did not publish
input digests to prove earlier file identity independently. Read `ready`
separately. An exact compressed source still needs a verified decode. Missing,
invalid and stale evidence return a nonzero exit. Available rows remain identifiable
by source even if another row blocks a requested suite. Use a narrower explicit
`--cases` selection for independent work. Report the omissions.

The supplied `dry-run.json` records the original read-only audit. The five raw
Y4Ms, both compressed sources, generated sample recipe and three pinned tools
passed. There were 44 VBR points, 30 with Y4M ready and 14 awaiting preparation.
The two Scroll targets also await a stock CRF 28 result. These are counts of
requests. The audit ran no encodes, decodes or scoring.

The separate `prepared.json` receipt is from a sequential `--prepare` on this
cloud host. Both complete decoded plane hashes match the pinned AVM catalogue.
Each prefix SHA-256 covers the complete Y4M including its header. The runner
checks these hashes on creation and reuse. All 44 requests now have source files.
The two Scroll targets still need a stock CRF 28 run. No encoded results or scores
are implied by source preparation.

| Generated or decoded file | File bytes | SHA-256 |
|---|---:|---|
| Scroll 96f | 11,059,819 | `42e7fa1eb9336a0c6e919ee0cdedc1209c2d2885c8981929f0ff6c66c0b2cc44` |
| Johnny 180f | 248,833,120 | `2d255865a4283ae83516032f5802baa1acd708a78d71e567430b5e09193f6c5d` |
| DrivingPOV 33f | 91,238,647 | `de0acf5261e6ed99e70dcd100a4813486bd0e7632b334301523485fcf9c05afa` |
| DrivingPOV 200f | 552,961,249 | `319e25e0e9455bd39d9cb4b4aa7ab3cb410f750382b18e2abcbe1a6f4f43f025` |

## Registered cases

| `--cases` | Input | Frames | Preset | kb/s | Keyint |
|---|---|---:|---|---|---:|
| [3199](https://github.com/splotlabs/splot/pull/3199) | SceneComposition_1 raw 1920×1080 15 fps | 130 | 8 | 135, 412 | 120 |
| [3186](https://github.com/splotlabs/splot/pull/3186) | Wikipedia raw 1920×1080 30 fps | 130 | 8 | 700 | 120 |
| [3094](https://github.com/splotlabs/splot/pull/3094) | Repository scroll 320×240 30 fps | 96 | 8 | stock CRF 28 payload rounded to kb/s | 240 |
| [2775](https://github.com/splotlabs/splot/issues/2775) | Johnny 1280×720 60 fps from QP 135 IVF | 180 | 8, 10 | 1000 | 120 |
| [3141](https://github.com/splotlabs/splot/pull/3141) | DrivingPOV 1280×720 10-bit 60000/1001 from QP 160 IVF | 33, 200 | 8, 10 | 2500 | 120 |
| ParkJoy | Calibration 480×270 50 fps | 130 | 8 | 250, 500, 1000, 2000 | 120 |
| SparksElevator | Calibration 480×270 10-bit 60000/1001 | 130 | 8 | 250, 500, 1000, 2000 | 120 |
| RedKayak | Out-of-fit control 640×360 30000/1001 | 130 | 8 | 250, 500, 1000, 2000 | 120 |

* For [#3190](https://github.com/splotlabs/splot/issues/3190) and Wikipedia use the
  full 130-frame Xiph masters pinned in the [#3136 source register](https://github.com/splotlabs/splot/issues/3136#issuecomment-8132330222).
  An IVF of the same name is a different experiment. Calibration and RedKayak use
  the same register. Only the two calibration titles have `split=cal`.
* Johnny and DrivingPOV use [EwoutH catalogue entries](https://github.com/splotlabs/splot/blob/abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a/tests/conformance/ewouth-av2.toml).
  Johnny has 318 records, a header count of 600 and 600 displays. DrivingPOV has
  131 records, a zero count and 209 displays. The [#3139 reproduction](https://github.com/splotlabs/splot/issues/3139)
  specifies this latter stream. Exclude its namesakes at QP 135, raw 130f,
  downscaled 360p or CBR 49f.
* The scroll follows [Splot's committed test](https://github.com/splotlabs/splot/blob/abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a/crates/splot-encode/src/rate_control_tests.rs#L1439-L1550)
  with the same samples, neutral chroma and six-line motion. The shift at index
  `i` is `6 × max(i − 48, 0)`. Index 49 is the first shifted frame. The older
  [#2803](https://github.com/splotlabs/splot/issues/2803) 640×480 recipe has
  no pinned pixels here and stays unmeasured. The #3199 dithered variant and the
  xtask Scroll source are separate tests.
* Historical reports use different revisions and some report coded bits or PSNR.
  These requests reproduce the input conditions at the frozen baseline. Repeating
  both VBR pass counts completes the pairs, including the extra Johnny P8
  single-pass control. All P5/P10 raw diagnostics are explicit opt-ins.

## Operator commands after scheduling

The stock scorer and encoder are from `abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a`.
The AVM decoder is from `01803db6afa5a0616702a3814fc5934ab9e99adf`.
`PIN` in `legacy.py` binds all three cloud executable hashes, including
`frame-score`. Changing machines requires reviewed hashes from the same
source revisions. The runner does not build tools or download assets.

```bash
# Optional staging. Decode each registered IVF once through the pinned stock
# decoder, compare every plane against the archived AVM digest and keep exact
# prefixes only. No encode in this step.
python3 legacy.py --prepare --root "$ROOT" > /tmp/legacy-prepared.json

# Run each of these sequentially, with no overlapping timing work.
python3 legacy.py --run --root "$ROOT" --controls > /tmp/legacy-stock.json
python3 legacy.py --run --root "$ROOT" --arm candidate --binary "$CANDIDATE" \
    --passes 2 > /tmp/legacy-candidate.json
```

`--run` includes missing preparation. `--controls` adds a stock Johnny CRF 30
encode and the 4,000/2,000 ms Scroll CBR control. The Scroll CRF 28 anchor is
mandatory even without that flag. Its target uses the actual stock IVF payload and
the test's positive nearest-integer rounding, with one kb/s minimum. Every arm
shares that target. CRF controls live under `_anchors`, outside VBR results.
Use a fresh arm for each binary or setting change. Do not run two workers on the
same arm or create a shared source cache concurrently.

```bash
# Additional calibration and separate out-of-fit validation. Leave RedKayak
# untouched during fitting. Use --midpoints only for the registered triggers.
python3 legacy.py --run --root "$ROOT" --cases ParkJoy,SparksElevator \
    --raw-presets 5,8,10 > /tmp/legacy-cal.json
python3 legacy.py --run --root "$ROOT" --cases RedKayak \
    --raw-presets 5,8,10 > /tmp/legacy-validation.json

# Supplemental example for one title needing the denser check. Repeat on the
# other arm with the same presets. Keep the original four points in the report.
python3 legacy.py --run --root "$ROOT" --cases ParkJoy --midpoints \
    > /tmp/legacy-denser.json

# Optional wider #3139 ladder at the two registered prefix lengths.
python3 legacy.py --run --root "$ROOT" --cases 3141 --drive-grid \
    > /tmp/legacy-drive.json

# Trace-capable research binaries only. Use a separate arm for each ablation.
python3 legacy.py --run --root "$ROOT" --cases 3094,3199,3186 \
    --arm opening --binary "$TRACED" --trace --passes 2 \
    --env SPLOT_RND_ALLOC=book,SPLOT_RND_OPEN=guard > /tmp/legacy-opening.json
```

The raw midpoint rates are 354, 707 and 1414 kb/s. `--drive-grid` adds 1000,
5000 and 10000 kb/s around the 2500 kb/s request. The historical single requests
cannot support BD-rate. Use the existing report module to evaluate only validated
curves with enough overlap and matching keys. Publish individual misses and include
both grids when densification is triggered.

## Reuse and review

The cache keeps about 904 MB of new source planes for all exact prefixes and
Scroll. Allow another 1.11 GB for the two largest simultaneous decoded outputs,
plus headers, compressed files, logs, traces and workspace. Raw controls are
read in place. Successful cached points must match the source, encoder, scoring
tools, arguments, pass evidence, bitstream hash, packet ledger and decoder
receipt. Repeating a command rechecks and reuses them. Preserve incomplete
directories for diagnosis. Move a failed directory outside the arm after
inspection before rerunning, or choose another arm. Keep media and path-bearing
receipts outside Git and public comments.

* `last-run.json` and `last-run.csv` describe the latest selection within each arm.
  Archive the redirected JSON per run. Use the per-point receipts for all earlier
  subsets. `scored.json` records the packet-based rate and signed error, keys,
  q saturation, bursts, temporal metrics and independent decode match.
* `legacy.json` separates coded CSV bits from delivered payload. Inspect the first
  31 packets, first 31 coded rows and coded rows with PTS below 31 separately.
  It includes q1 positions and arithmetic display quality for inclusive windows
  0, 1–16, 17–32, 33–64 and 65–end. The Scroll diagnostic uses the historical
  coded-frame PSNR-Y cap of 60 dB. The optional CBR check counts buffer underflows
  against packet bits. These diagnostics do not replace the pooled native scores.
* `--trace` requires two passes and joined evidence for retries and allocation.
  The existing exporter accepts each arm directory. Inspect its windows, retries,
  cumulative budget and overdraw together with actual rates before drawing
  conclusions about the opening.

```bash
BENCH=..
if [[ ! -f ../campaign.py ]]; then BENCH=../bench; fi
python3 "$BENCH/extract.py" "$ROOT/legacy-report" "stock=$ROOT/stock" \
    "candidate=$ROOT/candidate"
```
