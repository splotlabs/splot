# Encoder SIMD kernels

`ENC-SIMD-KERNELS` covers the private encoder dispatch trait. The other SIMD entry points live in the same `crates/splot-encode/src/kernels` directory. This inventory covers the calls containing `fearless_simd::dispatch!`, together with the compiler-vectorized residual entry point. The encoder receives strided `u16` planes at both bit depths. Open-loop motion search uses byte planes at both depths after conversion. A representation change there affects its callers as well as the kernel.

From the codec checkout, run the oracle tests and isolated timings separately.

```sh
cargo test --release --locked -p splot-encode --lib kernels::
cargo test --release --locked -p splot-encode --lib encoder_kernel_timings -- --ignored --nocapture --test-threads=1
SPLOT_KERNEL=encode/10/sse/32/ cargo test --release --locked -p splot-encode --lib encoder_kernel_timings -- --ignored --nocapture --test-threads=1
```

The timing labels include the bit depth and case. A dispatch-trait case runs the production path (`simd`) and the independent Rust reference (`reference`). The compiler can vectorize a reference. Direct filter and pyramid cases time the production path. Strided distortion blocks are 4×4, 8×8 and 32×32. Most row kernels operate on 256 samples. The `diff_mask/{length}` selectors cover 7, 8, 15, 16, 17, 64, 256 and 1024 samples at each depth. In-place CCTX, IST and best-motion cases include the cost of restoring their inputs. Existing correctness tests exercise irregular lengths and extreme values independently of timing.

## Edge lengths supplied by the encoder

These selectors use the coded plane dimensions. A signalled display cropping window can leave them unchanged. Cases run at both bit depths. Dispatch-trait selectors also take a `/simd` or `/reference` suffix.

| Selector after `encode/{bits}/` | One call and its source |
| --- | --- |
| `sse_row/136`, `tf_normalize/4` | The 136×72 temporal-filter fixture accumulates SSE across 136 luma samples. A 68-wide subsampled chroma row ends in a four-sample normalization after eight-sample quadrants (`temporal_filter.rs`, `filtering_removes_noise_along_the_motion`). |
| `cfl_downsample/31` | CfL's 62×46 input fixture has 62 luma samples and 31 chroma outputs per row. The 4:2:0 weights and clamped edges run inside the call (`cfl_filter.rs`, `picks_the_filter_that_made_the_chroma`). |
| `ccso/{4,8,36,72}`, `ccso_bo/{4,8,36,72}` | CCSO clamps each unit's horizontal span to the coded width. Using the 200×96 4:2:0 fixture dimensions, a 64-wide unit leaves 8 luma and 4 chroma samples, while a 128-wide unit leaves 72 and 36. CCSO unit size depends on tile layout and sequence settings (`loop_filter_ccso.rs`, `intra_frame_ccso_tests.rs`). |
| `wiener_pair_features/36`, `wiener_differences/36`, `wiener_chroma/36` | A 100-wide chroma plane from the 200×96 4:2:0 Wiener fixture has 36 samples after column 64. Each call processes one such visible row span (`loop_filter_wienerns.rs`, `intra_frame_wienerns_tests.rs`). |
| `gdf/13` | GDF clips the unit's right edge to the source width in `unit_scale_sums`. A 141-wide luma plane with a unit starting at column 128 leaves a 13-sample row. This is a synthetic edge shape. The existing 200-wide GDF stream fixture ends on an eight-sample boundary. |
| `row_hashes/57`, `column_hashes/57` | The 64-wide IntraBC plane has 57 legal horizontal starts for eight-sample runs (`intrabc.rs`, `finds_the_exact_earlier_copy`). A row-hash call reads 64 words. A column-hash call reads eight rows of 57 hashes. |
| `tpl_propagate/45` | Below the quarter-scale threshold, lookahead rounds each dimension up to 16-sample blocks (`lookahead.rs`, `tpl.rs`). A 136×72 frame has 9×5 costs, leaving one cost after the four-lane groups. |

## Width, algorithm and storage

Widths below describe the source operations. A 256-bit AVX2 register holds 16 words, eight 32-bit lanes or four 64-bit lanes. Short transforms and grouped search candidates can exhaust their independent inputs before filling it.

| Source module and timing case | Width and assessment |
| --- | --- |
| distortion — `sad`, `sad_row` | `u16×16` differences widen to eight `u32` accumulators. Four-pixel rows use eight candidates in parallel when the reference padding permits. The general search repeats SAD for each candidate, which repeats some loads. |
| distortion — `sse`, `sse_row` | Each difference is squared and accumulated into `u64×4`. Using only 16 or 32 bits for the total would lose information on the full input range. The row case has a scalar remainder. |
| distortion — `satd`, `residual` | The separable Hadamard butterfly uses four or eight independent `i32` columns according to tile size. Residual relies on LLVM to widen/subtract and store contiguous `i32` values row by row. |
| forward_transform — `forward_transform_2d`, `pair_sum`, `forward_lossless_4x4` | The dense transform does two passes on a 4- or 8-column strip with a temporary vector per row. Only a 64-wide/high original shape needs the pair-sum preprocessing. Height-only pairs add the two contiguous rows directly. Paired columns deinterleave and add eight outputs per group. A four-wide row uses four dword lanes and wider rows use eight. The lossless lifting transform uses four-element rows and transposes, including the horizontal/vertical DPCM variants. |
| quantize — `quantize`, `quantize_error`, weighted variants | Eight coefficients at a time, with exact reconstructed values and optional 64-bit squared error in one pass. Unweighted AC broadcasts a common step. Weighted input constructs lane-wise steps from coefficient-indexed records. The setup and repeated field loads deserve separate measurement. |
| ist — `forward_ist` | The kernel gathers coefficients by layout once, widens compact signed byte weights, then accumulates two eight-column dot products and scatters results. Gather/scatter are included in the timing. |
| compound — `compound_terms`, `mask_moments` | Separate contiguous arrays for `d·e` and `e²` let many masks reuse each block. Eight `i32` products widen to four-lane `i64` sums. Masks occupy one byte per sample. |
| compound — `diff_mask` | Sixteen word lanes produce sixteen byte weights. A partial final vector overlaps a preceding group. Short inputs load fixed-size spans from both ends, preserving the destination suffix. The bit-depth shift is 0 for 8-bit and 2 for 10-bit. |
| cctx — `cctx_stats`, `cctx_rotate` | Separate U/V coefficient arrays. Stats require signed wide products and three 64-bit sums. Rotation clamps and rotates eight pairs in `i32` lanes. |
| colours — `block_colours`, `nearest_colours` | The range scan uses eight `u16` lanes and the distinct-value palette fits one 16-lane register. For the sorted, distinct palettes supplied by the encoder, nearest-index counts crossed midpoints across 16 samples and narrows indices to bytes. Arbitrary palettes use distance comparisons. Select `nearest_colours/sorted{2,4,8}/{15,16,17,64,256}` to exercise palette setup, full vectors and tails. |
| hash — `row_hashes`, `column_hashes` | Eight adjacent starting positions share 32-bit polynomial weights. Row hashes use eight overlapping vector loads. Column hashes load one vector from each of eight rows. Arithmetic wraps by definition. |
| cfl — `cfl_downsample` | Three rows of two-to-one decimation, with shuffles for even and odd words and eight widened `i32` products. Border clamping and the tail go through a per-sample tap loop. |
| tcq — `tcq_step` | Eight trellis states match the eight `u64` lanes of the logical vector. AVX2 must split this across registers. Rate/distortion are separate contiguous arrays by slot. Final path selection permutes the candidate indices. |
| tpl — `tpl_propagate` | Four 64-bit products followed by integer division with a different divisor per lane. AVX2 provides no packed integer division. |
| motion — `sad8x8_x4`, `sad_quads`, `keep_best` | `sad8x8_x4` widens 16 bytes, scores four candidates and two adjacent blocks per step. The 8×8 byte sum fits a word. Aggregation and best-motion selection use four `u32` candidate lanes. The best record is one score plus two `i16` motion components. |
| motion — `downscale_row`, `rounded_half_row` | The byte pyramid averages four pixels with 128-bit shuffles. The closed-loop kernel loads 16 words at a time, forms eight rounded means, and repeats the last column at an odd boundary. |
| temporal_filter — `tf_weights`, `tf_accumulate`, `tf_normalize` | Sixteen quadrant weights combine widened products with per-lane division and table indexing. Accumulation widens eight samples to `u32`. Normalization divides widened sums by a common count, which is an opportunity to amortize exact division setup across a row. |
| ccso — `ccso`, `ccso_bo` | Sixteen words form band and edge classes. Repeated class IDs require correctly accumulated histograms. Separate class sums and counts hold `i64` and `u32` respectively. The 72- and 576-bin variants fit different cache footprints. |
| gdf — `gdf` | Eight samples share the source/filter loads across four candidate scales and the unfiltered sum. Products and clamping use `i32`, then squared error widens to 64 bits. |
| wiener — `wiener_pair_features`, `wiener_differences` | Contiguous word inputs widen to eight `i32` features at once. The reusable output vector preserves capacity. |
| wiener — `wiener_luma`, `wiener_chroma`, `wiener_class` | Eight sample lanes for 16- or 18-coefficient fits. A classified cell has four adjacent samples. The permanent normal-equation matrix stores its upper triangle. The hot lane accumulator reserves a square, including 120 unused pairs for 16 coefficients (3,840 bytes for eight-lane storage) and 153 for 18 coefficients (4,896 bytes). These figures are unused pair-array storage for the unclassified accumulator. The classified pair array reserves 1 MiB for 256 classes, 16×16 coefficients and four 32-bit lanes. `wiener_class/clustered` and `wiener_class/dispersed` each time a full 64×64 unit including final flush. Their 4×4 cells touch 16 clustered or all 256 dispersed class IDs. Both maps are synthetic. |

The source has scalar remainder loops in several production kernels, including SSE rows, compound terms, CCTX statistics, palette lookup and CCSO. CfL also uses per-sample taps at clamped edges. A reported main-loop width applies to complete vectors.

## x86-64 code generation

On the i7-12700H, rustc 1.100.0 targeting `x86-64-v3` emits YMM instructions in the production implementations of all 29 dispatch methods except two four-candidate motion operations. The SAD method calls a YMM implementation. `sad_quads` adds four packed scores with XMM `vpaddd`, and `keep_best` reduces four scores with XMM `vpminud`. The 4×4 lossless transform also uses XMM. `residual` contains YMM `vpmovzxwd` and `vpsubd`. `tf_weights`, `tf_normalize` and `tpl_propagate` contain scalar integer divides alongside their packed arithmetic.

A function can contain both a YMM vectorized remainder and a narrower main loop. In the original eight-word `diff_mask` and the range scan of `block_colours`, the main loop's min/max instructions take XMM operands. To inspect the current non-LTO library assembly with the configured CPU target, run `cargo rustc --release --locked -p splot-encode --lib -- -C lto=off --emit=asm` and find `splot_encode*.s` beneath the release build directory.

## Width experiments

The only production caller of `block_colours` scans 8×8. Compare its width
candidates at 64 samples. For `diff_mask`, include partial vectors and separate
8- and 10-bit shifts in the comparison.

Compared with the eight-word baseline, the sixteen-word implementation reduced instructions per 256-sample mask from 394 to 256 on x86-64-v3. The four interleaved native rounds reduced median CPU time by 34.0% at 8 bits and 35.7% at 10 bits. At eight samples the changes overlapped the control variation. The trial with a padded sixteen-word tail was rejected because it regressed short calls. For `colours_kernel`, change only the range reduction's `u16x8` chunks/min/max to `u16x16`. Keep the distinct-color pass identical. Use the same release profile for both builds, pin both binaries to the same core, and compare the corresponding timing labels on each machine.

## Isolated reference comparisons

The initial screen ran during concurrent compilation. Discard its wall-clock
ratios. Compare the production and reference labels on fixed work for small
SAD/SSE, height-only transform pair sums, CCTX statistics and IST. The
`reference` label executes optimized Rust, so inspect its machine code too.

[Encoder partial-vector row tracking](https://github.com/splotlabs/splot/issues/2222) lists the reachable scalar remainders and their existing correctness tests.
