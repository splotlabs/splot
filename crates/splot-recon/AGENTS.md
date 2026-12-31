# `splot-recon` Agent Rules

Read the repository root [AGENTS.md](../../AGENTS.md) together with this file.

## Ownership

`splot-recon` owns 64-byte-aligned, **16-sample border-padded** frame/reference storage (`PlaneBuf`, `SharedFrame`), the lightweight plane views (`PlaneSlice<'a, T>`, `PlaneMut<'a, T>`), all sample reconstruction and loop-filter kernels (intra, inverse transform, subpel MC, warp, optflow, deblock, CDEF, CCSO, GDF, WienerNS/LR, film grain, atlas blend), and raw/Y4M plane writers.

## Kernel and SIMD Rules

- **Default kernel shape**: write one `fearless_simd` kernel generic over `T: ReconSample` (`u8` and `u16`) whenever neither bit depth pays a cost.
- **Arch specializations require proof**: add AVX2 (`x86-64-v3`), NEON (`aarch64`), or Ice Lake AVX-512 versions (using safe `core::arch` intrinsics) only when `scripts/kernel-suite.py` or DynamoRIO proves a win over the generic kernel without regressing either 8-bit or 10-bit.
- **Zero runtime scalar sample loops**: never add scalar sample-processing code at runtime — not as a fallback, and not for tails, borders, odd widths, or rare modes. Cover edge widths with padded loads and masked or overlapping stores. Scalar sample loops belong only in `#[cfg(test)]` as correctness oracles.
- **Startup-only SIMD selection**: never probe CPU features or run `fearless_simd::dispatch!` inside kernels; accept `SimdBackend` or an explicit token from startup (`cargo xtask check-simd-policy`).
- **Avoid combinatorial monomorphization**: never multiply const generics (`width × h_taps × v_taps × clamp/Sink`, transform `size × kind × width`, etc.) across AVX2/AVX-512/SSE2 into dozens of clones. Specialize hot inner loops only on proven dimensions (`H`/`V` presence or hottest shapes), outline dynamic-stride fallback filters (`#[inline(never)]`), and share unified outer/sink/tail dispatch.
- **Protect L1i, `.rodata`, and scratch footprints**: reserve `#[inline(always)]` for small, measured hot inner loops and isolate large bit-depth/mode dispatch with `#[inline(never)]`; prefer narrow `u8` statics or fast byte/nibble `LazyLock` unpacking over pre-expanded `.rodata` or slow bit-by-bit startup unpacks (never put a `LazyLock` behind a per-block hot accessor); hold exclusive 8/16-bit scratch in tagged enums (`U8`/`U16`).

## Storage, Views, and Verification

- **No bespoke window or rect wrappers**: borrow `PlaneSlice` / `PlaneMut` directly, fast-path inter prediction directly on the 16-sample padded reference border whenever the MV bounding box fits, and validate geometry at frame/tile entry rather than per-block helpers.
- **Zero-copy media buffers**: never derive `Clone` on frame/plane storage or copy plane memory without a specific `splot-copy-ok: <reason>` boundary marker (`cargo xtask check-zero-copy-policy`).
- **Oracle lane tests**: every touched SIMD kernel needs compact seeded-random and extreme-value (`0`, `max`, alternating `0`/`max` across lane boundaries) tests against its `#[cfg(test)]` scalar oracle.
- **Cross-target lint**: on non-x86 hosts, verify `x86_64` code with `cargo clippy --workspace --all-features --no-deps --target x86_64-apple-darwin --locked -- -D warnings`.
