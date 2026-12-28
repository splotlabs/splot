<!-- SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 -->
<!-- SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> -->

# Native handoff for #3223 and #3224

## Decide whether to run

Treat [#3222](https://github.com/splotlabs/splot/issues/3222) as the release decision for entry to qualification. Check it before opening any sealed master.

| State | Action |
|---|---|
| Decision pending | Rehearse on the development inputs only. Keep both hardware issues pending. |
| No candidate clears development | Keep stock, retain accepted independent fixes and reference the #3222 decision from the hardware and release records. Report no native run. Leave the masters sealed. |
| Approved candidate and immutable register | Record the decision URL and the exact stock, candidate, research harness, manifest and workload hashes. Use those identities on both hosts. Proceed only after the development checks below. |

The tests and smoke commands below do not qualify a host. A hardware issue needs its physical machine's evidence. The timing scripts do not approve an algorithm, merge a revision or publish claims. A recipe with `mode` equal to `no-go` refuses to start.

## Record the host before staging

Use Bash and Python 3.11+ in the pinned research checkout's `research/av2-vbr/timing` directory. Keep this checkout separate from source builds. Set `PROFILE=apple` on native arm64 macOS and `PROFILE=intel` on native x86-64 Linux. Set `RUN` to an absolute, new private directory and `HARNESS_SHA` to the reviewed research revision.

```bash
set -euo pipefail
umask 077
test "$(git rev-parse HEAD)" = "$HARNESS_SHA"
git diff --exit-code HEAD -- ..
mkdir "$RUN"
python3 -S - "$PROFILE" "$RUN/host.json" <<'PY'
from pathlib import Path
import sys
import frozen, host, setup_plan
from native import campaign
profile = sys.argv[1]
machine = host.inventory()
budgets = {"apple": ("1T", "4T"), "intel": ("1T", "4T", "all")}[profile]
selection = {b: setup_plan.placement(machine, profile, b) for b in budgets}
state = host.conditions()
faults = host.drift(state, state)
gaps = host.missing(machine, state)
campaign.write_json(Path(sys.argv[2]), dict(machine=machine, conditions=state,
    budgets=selection, faults=faults, gaps=gaps, harness=frozen.sources()))
print(profile, selection, faults, gaps)
if faults:
    raise SystemExit("Restore AC and stable power and cooling before proceeding")
PY
```

Record missing telemetry separately. Log sustained temperature, power, throttling, competing work and any migration with host tools outside the timed regions. Snapshots can miss events. Avoid tracing profilers inside the paired processes.

* **Apple M2 Max.** Require the native scheduler, native Python and arm64-capable binaries. Log macOS version, `pmset` state and the performance and efficiency core counts. Use encoder worker counts 1 and 4. macOS can migrate work. Do not claim hard pinning. In particular SVT's logical processor level cannot prove a worker cap.
* **Intel Core i7-12700H.** Confirm the SKU, x86-64-v3 support, microcode and bare metal. Use `taskset` from util-linux. The runner selects one or four distinct physical P-cores and avoids sibling duplication. It separately records a whole-CPU placement across every online logical CPU. Require consistent P/E and SMT masks, governor, limits and turbo settings. A VM, incomplete affinity or insufficient CPU quota cannot qualify.

## Build and pin the tools

Use clean, separate source trees. Set `SPLOT_BASE`, `SPLOT_CANDIDATE`, `CANDIDATE_SHA` and `AVM_SOURCE` as in [the staging guide](../qualification/README.md). These are absolute paths except the full approved SHA. Skip candidate commands when none exists. Use the actual stock toolchain and checked-in flags for both Splot builds. Keep default Cargo target paths. Build the decoder separately using [the stock CI revision and options](https://github.com/splotlabs/splot/blob/abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a/.github/workflows/ci.yml#L325-L351). A generic CPU selection here is for the independent decoder.

```bash
set -euo pipefail
test -z "${RUSTFLAGS:-}${CARGO_ENCODED_RUSTFLAGS:-}${CARGO_TARGET_DIR:-}"
test "$(git -C "$SPLOT_BASE" rev-parse HEAD)" = abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a
test "$(git -C "$SPLOT_CANDIDATE" rev-parse HEAD)" = "$CANDIDATE_SHA"
test "$(git -C "$AVM_SOURCE" rev-parse HEAD)" = 01803db6afa5a0616702a3814fc5934ab9e99adf
for src in "$SPLOT_BASE" "$SPLOT_CANDIDATE" "$AVM_SOURCE"; do
    test -z "$(git -C "$src" status --porcelain --untracked-files=no)"
done
rustc +1.100.1 -Vv > "$RUN/rustc.txt"
cmake --version > "$RUN/cmake.txt"
cmake -S "$AVM_SOURCE" -B "$RUN/oracle" -DCMAKE_BUILD_TYPE=Release \
    -DAVM_TARGET_CPU=generic -DCONFIG_AV2_ENCODER=0 -DENABLE_DOCS=0 \
    -DENABLE_EXAMPLES=0 -DENABLE_TESTS=0 -DENABLE_TOOLS=0
cmake --build "$RUN/oracle" --target avmdec -j 1
export AVMDEC="$RUN/oracle/avmdec" SPLOT_AVM_DECODER="$RUN/oracle/avmdec"
export FRAME_SCORE="$RUN/frame-score"
for src in "$SPLOT_BASE" "$SPLOT_CANDIDATE"; do
    (cd "$src" && cargo +1.100.1 build --release --locked -p splot-cli)
done
bash ../build-score.sh "$SPLOT_BASE" "$FRAME_SCORE"
STOCK_BIN="$SPLOT_BASE/target/release/splot"
CANDIDATE_BIN="$SPLOT_CANDIDATE/target/release/splot"
python3 -S - "$STOCK_BIN" "$CANDIDATE_BIN" "$FRAME_SCORE" "$AVMDEC" <<'PY'
import os, platform, sys
import host
from native import digest
for path in sys.argv[1:]:
    if not os.access(path, os.X_OK):
        raise SystemExit(f"Unavailable tool {path}")
    host.require_native(path, platform.system())
    print(digest(path), path)
PY
```

Use a Bash version compatible with the scorer build script. Its stock target must contain a single release encoder library. Save compiler versions, build logs, executable hashes and runtime SIMD evidence. The harness checks architecture compatibility including arm64 slices of universal binaries. Binary headers alone cannot establish which instructions actually ran.

The compact [timing recipe](README.md#lock-the-native-workload) requires a `builds` entry for every encoder **and** the pinned decoder. Key each entry by exactly the executable string used in `settings` or `tools.avmdec`. Supply `revision`, `checkout`, `binary_sha256`, `build_command`, `toolchain` and `target_flags`. Use the clean stock binary for `tools.splot` and the stock-linked scorer for `tools.frame_score`. Recompute the three host-local tool hashes. The workload lock includes the research measurement sources, scoring source, build script and exclusion history. Archive the matching research tree for replay.

### Rivals

Use only reviewed, legal settings with actual pass evidence. Check each release and its platform support during development. Preserve the versions selected in #3222 across qualification hosts. For the [SVT-AV2 v0.1 reference](https://github.com/AOMediaCodec/SVT-AV2/tree/3864e443b70b4669d591078865617641ad4833c3), set `SVT_SOURCE` to its clean checkout. Use a native C compiler and CMake. x86-64 also needs NASM 2.14 or newer.

```bash
test "$(git -C "$SVT_SOURCE" rev-parse HEAD)" = 3864e443b70b4669d591078865617641ad4833c3
cmake -S "$SVT_SOURCE" -B "$RUN/svt-build" -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_SHARED_LIBS=OFF -DBUILD_TESTING=OFF
cmake --build "$RUN/svt-build" -j 1
SVT_BIN="$SVT_SOURCE/Bin/Release/svtav2"
test -x "$SVT_BIN"
"$SVT_BIN" --version
```

Record effective SIMD and compile options on each host. Check the two pass logs, fresh `pass.log`, actual keys and implied output counts on development samples. The generic `avmdec` build cannot supply an encoder. A separate encoder-enabled AVM build may require downloading and compiling its ML dependencies. The [AVM revision investigated](https://github.com/AOMediaCodec/avm/tree/f99a6bb5619da936c820f12783710ad4df81d2b8) and [CPU fork](https://github.com/baiango/avm-gpu/tree/6f6eebd395c32a4560552fe9a1c2b857e26011ed) need a verified native `avmenc`. The [NYAV2 revision investigated](https://github.com/marwuint/nyav2/tree/d388c2d2a2751dddd31ae99e79579c5301a203eb) requires GCC 16+ with C++26 and Meson. Unsupported builds, missing tools and one-pass fallback are evidence gaps. Do not silently drop a locked competitor, substitute an untested build or copy an executable between hosts.

## Run development controls before long jobs

Use the [original laboratory inputs](https://github.com/splotlabs/splot/tree/7da61029e57086bd867cec32da7ffcefcf49b5da/research/two-pass-vbr). Set `LAB` so that `$LAB/data/inputs` contains `tile.y4m`, `moving.y4m` and `zoom10.y4m`. The small controls use these exact digests only. An unresolved failure needs investigation before qualification.

```bash
set -euo pipefail
export SPLOT_BASE SPLOT_AVM_DECODER
python3 -S -m unittest discover -s . -v
for src in "$SPLOT_BASE" "$SPLOT_CANDIDATE"; do
    (
        cd "$src"
        cargo +1.100.1 test --locked -p splot-encode --test packet_identity
        cargo +1.100.1 test --locked -p splot-encode --lib rate_control::tests
        cargo +1.100.1 test --locked -p splot-encode --lib \
            rate_control::tests::avm_decodes_rate_controlled_streams_like_splot -- --exact --ignored
    )
done
python3 -S sanity.py "$PROFILE" "$LAB/data/inputs" "$STOCK_BIN" "$CANDIDATE_BIN" \
    "$AVMDEC" "$RUN/controls"
```

`sanity.py` reproduces the original explicit tile request, both passes on moving auto, natural and screen, and both passes on 10-bit zoom. It compares 1T and 4T hashes, strict validation, identical AVM and Splot decoded bytes and unchanged one-pass output. Only the exact stock tile error is expected. Review `rows.json` for opening shares at packets 9, 22, 24, 48, 72 and 96. A candidate auto two-pass error above 5% or an exhausted title budget by packet 24 stops this smoke check. These thresholds apply to that development input. Retain every failure and run the [full paired campaign](README.md#run-one-job-at-a-time) only after all preceding evidence is reviewed.

## Keep independent diagnostics separate

Use [the owner's measurement protocol](https://github.com/splotlabs/splot/issues/3136#issuecomment-8150003307). SSIMULACRA2 uses version 0.5.1 on limited-range BT.709, averaging every second frame from frame zero. CVVDP uses 0.5.8 with PyTorch 2.16.0 and the `standard_fhd` display, full-screen with aspect ratio preserved. Record unsupported color formats and unavailable tools. Report PSNR-Y separately. Name the implementation used for any MS-SSIM measurement.

**Only the owner on their Mac** may run FFmpeg or VMAF. These tools have no role in the scripts, builds, timing jobs or CI. If available, retain a separate diagnostic table using the owner's [libvmaf settings](https://github.com/splotlabs/splot/issues/3136#issuecomment-8132330222). Use libvmaf 3.2.1, VMAF v1.0.16, 1080p 3H or 2160p 1.5H for 4K and the high-frame-rate variant above 45 fps. Label scores above 99 as saturated. For the owner's luma MS-SSIM use `float_ms_ssim` and `-10 log10(1 - mean)`. Keep VMAF diagnostic, without a release threshold. Neither host may inherit a metric from a different stream or machine.

Archive the full score directories and both probe build receipts privately. Keep all process logs, the host snapshots, suite digest and the five timing directories. Recheck each host independently and perform the [cross-host audit](README.md#read-the-evidence) before any outcome in #3225. Account for the 395.7 GiB of sealed planes plus framing, decoded working files and outputs. The longest title alone needs about 52 GiB per uncompressed 4:2:0 10-bit copy. Never reuse qualification titles to tune a failed candidate.
