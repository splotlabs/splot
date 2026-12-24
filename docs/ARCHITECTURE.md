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

`splot-encode` is a staged pipeline (`SourceFrame`/Y4M -> GOP/reference plan ->
`RateController` -> frame coding: partition, mode decision, transform/quant,
tile writer -> temporal unit/IVF):

- 8-bit video has `u8` samples and 10-bit video `u16` samples in every frame
  buffer. `frame::sample_type` gives the type for a bit depth and `ByDepth`
  holds the owner of the samples in that type. Search code calls block
  operations through `depth_methods!`, which selects the type once for each
  operation, so partition, mode, rate, and syntax code has no type parameter.
- Tile and header syntax writers live in `splot-encode`, reusing shared pure
  CDF/context/MV-resolution helpers from `splot-core` and `splot-decode` and
  calling `splot-recon` kernels. Tests compare coded frames sample-for-sample
  against `splot-decode` (and AVM under `SPLOT_AVM_DECODER`).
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
  `FrameMut`; immutable frames share explicitly via `SharedFrame` without
  implicit `Clone` on storage. Intentional copies carry `splot-copy-ok: <reason>`.
  `PlaneBuf` is 64-byte aligned with 64-byte stride alignment and 16-sample
  padded borders (`cargo xtask check-zero-copy-policy`).
- **Unsafe and errors**: `unsafe_code = "forbid"` workspace-wide except reviewed
  blocks in `splot-decode`, `splot-parallel`, `splot-recon`, and `splot-capi`.
  Libraries return typed errors without panicking on malformed input; `anyhow`
  is restricted to `splot-cli` and `xtask`.
