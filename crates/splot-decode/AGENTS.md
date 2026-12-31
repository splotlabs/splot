# `splot-decode` Agent Rules

Read the repository root [AGENTS.md](../../AGENTS.md) together with this file.

## Ownership

`splot-decode` owns stream/OPS planning, entropy and tile syntax decoding, MV-stack and prediction parameter unpacking, SB-row rolling pipeline orchestration on `splot-parallel::RowScheduler`, the streaming `Decoder` API, and `#[cfg(feature = "block-evidence")]` telemetry.

## Hard Rules

- **No encoder facades or writers**: `splot-encode` owns encoding, trial rollback, and bitstream writers. Expose only genuinely shared pure CDF/context/MV-resolution helpers.
- **No raw pixel SIMD kernels**: all sample and filter loops belong in `splot-recon`; `splot-decode` unpacks syntax/tile parameters and orchestrates SB rows.
- **Single rolling SB-row loop-filter pipeline**: run `deblock -> CDEF -> CCSO/GDF -> WienerNS/LR -> border-extension` in one cache-resident SB-row pass using the shared rolling line buffer. Never add whole-plane staging copies (`StripePlane`, `CdefFrame`).
- **Flat sentinel-padded `MiGrid`**: pack per-block metadata into the 1-MI top/left sentinel-padded `MiBlockInfo` grid so neighbor lookups stay branchless. Do not add separate per-MI heap grids.
- **Zero-cost `block-evidence` isolation**: every evidence struct, collection hook, and conversion must compile out completely (`0` bytes, `0` branches) when `feature = "block-evidence"` is disabled.
- **`opt-level=0` stack safety**: never put unconditional `#[inline(always)]` on `#[cold]` fallbacks or helpers reachable from recursive partition traversal (`tree_walk.rs`, `partition_read.rs`); gate release-only forced inlining there with `#[cfg_attr(not(debug_assertions), expect(clippy::inline_always), inline(always))]` so 2 MiB worker stacks do not overflow in `CI/generic-x86`.
- **Domain module names**: organize modules by AV2/decoder domain (`bitstream`, `entropy`, `tile`, `prediction`, `residual`, `reference`, `filters`, `output`, `pipeline`, `support`, `diagnostic`). Never add `runtime_minimal`, `runtime2`, `misc`, or fixture-named modules.
- **C ABI parity**: any public API change on `Decoder`, `DecoderSettings`, or `Picture` must mirror in `splot-capi` (`splot.h`, `abi.rs`) or document why a C host does not need it.
- **Push `<u8>`/`<u16>` down to sample kernels**: keep tile/block planning, MV/reference setup, and optflow/intra orchestration non-generic over `ReconSample`, and outline cold edge fallbacks and rare intra modes (`#[inline(never)]`) so 8-bit and 10-bit do not duplicate multi-kilobyte dispatch.
- **Keep errors and hot structs small**: box cold/large error payloads, use `debug_as_display!` instead of `#[derive(Debug)]` on `thiserror` errors, and avoid widening per-MI, per-block (`InterBlock`), scratch (`SearchBuf`), or rolling-buffer structs (box rare fields or move to side tables).

## Verification

- Decode changes must remain byte-exact on EwoutH AV2 8-bit and 10-bit streams (`decode --output-format hash`) across `--threads=1`, an odd count (`7`), and `--threads=12`.
- Compare `--threads=1` instructions retired (`/usr/bin/time -l`) for single-thread/kernel changes and alternating wall-clock runs for scheduling changes.
