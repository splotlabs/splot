# Architecture

`splot` splits AV2 syntax, validation, reconstruction, runtime orchestration,
and CLI presentation into independently reviewable crates.

## Dependency Direction

```text
splot-cli ───────┬──> splot-validate ───> splot-parser ──> splot-core ──> splot-tables
                 ├──> splot-decode   ───> splot-core, splot-parallel, splot-recon
                 ├──> splot-encode   ───> splot-core, splot-parallel, splot-recon, splot-decode
                 ├──> splot-parallel
                 └──> splot-core
```

- `splot-core` depends only on `splot-tables`, which has no dependencies;
  `splot-recon` depends only on both. `splot-parallel` has no `splot-*` dependencies.
- Nothing depends on `splot-cli` or `splot-capi`; out-of-workspace `fuzz` tests
  library APIs; `xtask` is standalone. Gate: `cargo xtask check-dependency-direction`.

## Crate Roles

- `splot-core`: AV2 syntax model, `BitReader`, Annex B/IVF/OBU parsers, canonical
  HLS/DPB/layer state machine, and typed parse errors.
- `splot-parser`: stream framing, payload facts, frame units, stream information and random access evidence, without rules or decoding.
- `splot-validate`: thin multi-diagnostic lint layer over `splot-parser`.
- `splot-parallel`: sole approved concurrency runtime (`WorkerPool`, `RowScheduler`).
- `splot-tables`: generated AV2 § 9 tables, dependency-free.
- `splot-recon`: 16-sample border-padded frame/reference storage, `PlaneSlice` /
  `PlaneMut`, SIMD reconstruction and loop-filter kernels, raw/Y4M writers.
- `splot-decode`: stream/OPS planning, entropy/tile decoding, sentinel-padded
  `MiGrid`, rolling SB-row loop-filter orchestration, and streaming `Decoder`.
- `splot-encode`: encoder API, tile/header writers, Y4M input, IVF output.
- `splot-cli`: thin CLI, SHA-256 frame hashing, and output formatting.
- `splot-capi`: streaming decoder C ABI (`splot.h`).
- `xtask`: repository automation and CI gates.

## Encoder

Pipeline: `SourceFrame`/Y4M -> GOP/reference plan -> `RateController` -> partition,
mode decision, transform/quant, tile writer -> temporal unit/IVF.

- `ByDepth` holds the frame samples: `u8` for 8-bit video, `u16` for 10-bit video.
  `depth_methods!` selects the type once for each block operation, so partition,
  mode, rate, and syntax code has no type parameter.
- Tile and header syntax writers reuse the CDF/context/MV-resolution helpers of
  `splot-core` and `splot-decode` and the kernels of `splot-recon`. Tests compare
  coded frames with `splot-decode` (and AVM under `SPLOT_AVM_DECODER`) by sample.
- RD trial coding runs the tile writer into a rate sink and rolls back via an
  exact snapshot (including append-only records) so no second syntax walk exists.
- Speed presets are rows of one data table. Hot encoder kernels pair scalar and
  SIMD paths verified bit-for-bit by property tests.
- Tiles and frame waves code in parallel on `WorkerPool` with coding-order
  reference updates, keeping output invariant to thread count.

## Concurrency, Zero-Copy, and Unsafe

- **Concurrency**: only `splot-parallel` may spawn threads; external thread-pool
  and async crates are banned (`cargo xtask check-concurrency-policy`).
- **Zero-copy**: algorithms borrow `PlaneSlice`, `PlaneMut`, `FrameRef`, or
  `FrameMut`; immutable frames share via `SharedFrame`, and storage has no `Clone`.
  Intentional copies carry `splot-copy-ok: <reason>`. `PlaneBuf` has 64-byte aligned
  rows and 16-sample padded borders (`cargo xtask check-zero-copy-policy`).
- **Unsafe and errors**: `unsafe_code = "forbid"` workspace-wide except reviewed
  blocks in `splot-decode`, `splot-parallel`, `splot-recon`, and `splot-capi`.
  Libraries return typed errors without panicking on malformed input; `anyhow`
  is restricted to `splot-cli` and `xtask`.
