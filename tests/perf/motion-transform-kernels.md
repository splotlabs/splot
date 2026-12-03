# Motion and transform kernels

The timing target exercises the checked reconstruction entry points with retained buffers and deterministic inputs. Use an individual label, such as `SPLOT_KERNEL=subpel/10/16x16/two-pass`, to repeat one case. Omit the variable to time all cases. Run the tests on one pinned core with `--test-threads=1`. The output unit is one call, which can include a pair or four cells where the label says so.

```sh
taskset -c 6 cargo test --release --locked -p splot-recon --test motion_transform_kernels -- --ignored --nocapture --test-threads=1
```

Set `SPLOT_SIMD` to `auto`, `avx2`, `sse2`, `avx512` or `neon` to request a backend. The test reports the resolved backend. Compare SSE2 and AVX2 using the **same** generic x86-64 binary built with `RUSTFLAGS='-C target-cpu=x86-64'`. The ordinary v3 build specializes at compile time. For correctness, run `cargo test --release --locked -p splot-recon --lib` to exercise the existing spec traces, scalar references and extreme-input tests.

Paths below are relative to `crates/splot-recon/src`. A row groups shared helper functions by the production kernel that calls them. The 8-bit cases allocate byte samples and the 10-bit cases allocate two-byte samples.

| Kernel and source | Vector width, arithmetic and data layout on x86-64-v3 | Timing selector |
| --- | --- | --- |
| Single-reference copy and convolution, `subpel_mc/{fullpel_u8,copy,block,portable,rows}.rs`, `subpel_mc/{eight_bit,sixteen_bit}/avx2.rs` | Full-pel can copy rows. Zero phase skips one filter pass. The AVX2 byte path uses 256-bit paired byte multiply-adds, 16 outputs per strip or pairs of short rows. The word path computes eight 32-bit outputs with paired 16-bit taps and retains the sliding vertical window in registers. Scaled, clipped and unusual shapes have different address costs. Portable unscaled filtering uses eight 16-bit lanes. | `subpel/{8,10}/{4,8,16,32}x…/{copy,horizontal,vertical,two-pass,scaled,border}` |
| Compound prep, weighted average and paired reference kernels, `subpel_mc.rs`, `subpel_mc/{eight_bit,sixteen_bit}.rs`, AVX2 modules above | Prep writes signed intermediates. AVX2 accepts a narrower 16-bit predictor on the byte path and the two-reference fast path can retain it in small local storage. The standalone prep/average fixtures use a 32-bit predictor at both depths and also exercise a 16-bit predictor at byte depth. Each sink and the paired call is timed independently. | `/compound-prep`, `/compound-average`, `/compound-{prep,average}-i16`, `/compound-pair` |
| 4×4 and 8×8 compound cell program, `subpel_mc/cell.rs`, `eight_bit/avx2/cell.rs` and `sixteen_bit/avx2/cells.rs` under `subpel_mc/` | Packed cells keep small predictions in registers. A program entry occupies 56 bytes of output coordinates and two placements. Fixed capacity is 256 entries. Timing reuses the program, keeping construction outside the measurement. | `/cells4-four`, `/cells8-four` |
| Bilinear interpolation, SAD and refine-MV search, `subpel_mc/{refinemv_window,search_window}.rs` | The byte implementation packs 16- or 24-wide search windows and batches candidate SADs with AVX2. Word windows use 16-bit storage and downshift SAD by depth. The compact inner clipping rectangle selects the specialized byte window. Test centre acceptance separately from the full search. | `refinemv/`, `/bilinear16` |
| TIP overlap, `subpel_mc/tip_overlap.rs` | Eight retained columns of 12 rows require 192 bytes in either sample depth. AVX2 can operate on a wider register than the eight 16-bit output columns here. The adjacent block reuses the carried columns. | `tip/` |
| Affine warp, `warp_prediction.rs`, `warp_prediction/eight_bit.rs` | Each output section is 8×8. Sheared byte interiors use packed signed byte taps, register shuffles and 256-bit dot products. The word path uses eight 32-bit accumulators, retaining a 15×8 array of 16-bit intermediates. Border handling changes sample addressing. Separate models exercise true two-tap translation and row-invariant shear. The sheared byte compound fixture exercises the `gather::rows_u64` helper. `gathers_the_masked_rows_in_lane_order` checks the helper directly. Preparation of the affine model is outside the clipped and compound timings. | `warp/{8,10}/{translation,two-tap,row-invariant,sheared,border}/{clipped,compound}` |
| Extended warp, `warp_prediction/ext_unit.rs` | Six-tap, 4×4 unit. One 256-bit word vector computes multiple column products. A 36-word intermediate feeds the vertical dot products. The checked public call includes coordinate projection. The scaled case exercises the shared scalar implementation. | `/extended` |
| Optical-flow gradients, sums and solve, `optflow.rs`, `optflow/x86_sums.rs` | Packed byte inputs are eight 64-bit rows per reference. The x86 kernel pairs rows in 16 word lanes and uses AVX2 SAD plus 32-bit product accumulation. Distances and the linear solve use scalar integers. The generic block kernel reuses its delta scratch. Packed, strided and block geometry costs differ. The packed SAD-only case changes one sample in each of five rows, giving normalized SAD 5. Threshold 5 enters the solve and 6 takes the early return. | `optflow/` |
| Matrix transform and fused residual add, `inverse_transform_2d.rs`, `inverse_transform_2d_8bit.rs`, `inverse_transform_2d_8bit/avx2{,/tables}.rs` | AVX2 byte add packs column-pair row outputs as `pmaddwd` operands and factors the DCT by even and odd terms. A 10-bit row bound needs wider intermediates. The portable path computes in 32-bit lanes. Scratch for add is two retained 32×32 arrays of 32-bit elements. Walsh operates on four 32-bit lanes matching its four columns. | `transform/` with `/dct`, `/walsh`, `/identity` or `/add-` including DC-only, short-prefix and dense DCT cases |
| Lossless IDTX, horizontal/vertical DPCM and 64-side duplication, `inverse_transform_2d_outer.rs` | Shift and vertical adds use four 32-bit lanes. Horizontal scan carries a prefix across groups of four. Duplicating columns interleaves a four-element vector into eight outputs. 64-side output expands the adjusted 32-side input. | `/shift`, `/dpcm-h`, `/dpcm-v`, `/64x64/` |
| Dequant and cross-chroma rotation, `dequant_process.rs`, `dequant_process/cctx.rs` | Eight 32-bit lanes preserve the normative 24-bit product before shifting. CCTX dequantizes two separate chroma arrays and combines corresponding coefficients. Built-in matrix weights are packed bytes expanded to lanes. User-matrix coordinate mapping and bounds checks execute per coefficient and deserve a separate timing. | `dequant/`, `cctx/` with `/flat`, `/builtin` or `/user` |
| Secondary inverse transform and fused add, `secondary_transform.rs` | The 8×8 case accumulates 48 outputs in six 256-bit vectors over paired packed 16-bit rows. Inputs outside the 16-bit range take the wide-coefficient path. Output layout can transpose, and a scan-prefix entry accepts quantized coefficients directly. The 4×4 and 8×8 scan fixtures include transposed output at both depths, and 10-bit coefficients outside the signed 16-bit range with both output layouts. They use 8 and 32 primary-scan inputs respectively. | `ist/` with `/scan`, `/scan-transposed`, `/scan-wide`, `/scan-wide-transposed` or `/add` |

### Host checks

The original 290 cases ran on an i7-12700H with Rust 1.100.0 at codec revision `f2c7fc02`. The v3 release build selected AVX2. A second release binary built with `target-cpu=x86-64` ran every case on both SSE2 and AVX2. An unstripped v3 executable linked to the optimized reconstruction library showed YMM `vpmaddubsw` in byte search, `vpmaddwd` in word subpel, warp and IST, and `vpmulld` in dequantization. The outer transform uses mostly XMM operations.

A fixed-work generic-build driver executed 1,024 calls to the 10-bit built-in QM dequantizer with 1,021 input coefficients in a 32×32 block. Callgrind 3.26.0 counted 27,269,709 guest instructions with SSE2 and 45,768,271 with AVX2 for the entire process. Both outputs had the same checksum (43,836). The repository's DynamoRIO client independently counted 26,297 SSE2 and 44,362 AVX2 main-executable instructions per additional call by differencing 1,024 and 2,048 calls. With the same generic reconstruction library, upstream checkasm checked every output coefficient, alternated output buffers, and sampled the isolated function on P-core 2 using its x86 TSC timer. In four 50 ms comparisons, AVX2 took 1.93–2.80 times the SSE2 time. The SSE2/SSE2 control ratio ranged from 0.83 to 0.97. Disassembly shows that the AVX2 specialization of `qm_weighted_lanes` calls out of line for individual shifts, multiplies and comparisons and reserves 384 bytes of stack. This observation applies to the generic build. The default v3 build requires a separate comparison.

Square shapes and a hot working set are deliberate. The timing target exercises representative geometry and input ranges. Private inlined helpers share the entry-point measurement, and the parity suite additionally covers rectangular, sparse, extreme-value and edge conditions. Native NEON and AVX-512 need hosts that expose those backends.

Wrapping the lane arithmetic in the existing `in_scope!` keeps its operations
within the selected target-feature scope. In matched generic application-release
builds, 10,000 versus 20,000 calls gave 44,364 → 16,848 dynamic instructions per
AVX2 block. SSE2 was 27,054 in both. Six rounds at N=350,000 and 2N measured
a median paired AVX2 CPU-time reduction of 53.6% (range 44.3–66.1%). The
interleaved baseline/baseline control ranged from −28.0% to +17.2%. SSE2's
timing changes overlapped its control. This comparison uses the application
panic strategy; the earlier checkasm comparison linked release test libraries.

### Repeat the 32×32 quantization-matrix measurement

Build the test executable once in each checkout. Both must include the same
fixture. The fixed input contains 1,021 coefficients, `i % 255 - 123`, and the
last three coefficients in the output block are zero. From the codec checkout,

```sh
RUSTFLAGS='-C target-cpu=x86-64' cargo test --release --locked -p splot-recon --test motion_transform_kernels --no-run
```

Use the executable paths printed by Cargo. The following comparison runs only
the selected AVX2 kernel and interleaves a second baseline to measure noise.

```sh
taskset -c 2 python3 scripts/compare-kernels.py ./before ./after --test residual \
  --case dequant/10/32x32/builtin --before-backend avx2 --after-backend avx2 \
  --cpu-time --calls 350000 --control --pairs 6
```

For a quick functional check of that workload, run one executable with
`SPLOT_SIMD=avx2 SPLOT_KERNEL=dequant/10/32x32/builtin SPLOT_KERNEL_CALLS=10000 ./after residual --ignored --nocapture`.
