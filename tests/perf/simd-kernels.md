# Isolated SIMD kernel measurements

Use a release build, run one test thread, and pin the measurement process to one
physical core. Each label names the work done by one call. Independent scalar
references, spec traces and backend parity tests run separately from the timer.
The timer warms the case, calibrates a batch to at least 5 ms, warms it for another 30 ms, and prints the
median and range of nine batch averages in ns/call. Setup and allocation stay
outside the loop unless the label or family notes say otherwise. Inputs are
cache-hot. Row width, subsampling, clipping and data distribution can change
which implementation wins.

| Area | Inventory and individual selectors |
| --- | --- |
| Entropy and decoder | Table below |
| Reconstruction filters, intra and output | [Reconstruction filter inventory](recon-filter-kernels.md) |
| Motion compensation and residual transforms | [Motion and transform inventory](motion-transform-kernels.md) |
| Encoder | [Encoder inventory](encoder-kernels.md) |

## List and check every registered fixture

From the checkout, `python3 scripts/kernel-suite.py list` builds the optimized
suites once and prints their case labels. `python3 scripts/kernel-suite.py smoke`
executes each fixture once. Use `--suite splot_encode` to build and run only the encoder fixtures,
`--case` to select a substring, `--binaries` to
print the exact executables for the comparison runner, or `--profile ci-release`
for a quicker optimized build. `screen` uses 100 µs batches and a 1 ms warmup
per case to locate candidates quickly. `time` runs the longer native wall-time sampler.
Use a quiet core and a paired control before interpreting a change.

## Run one case

From the codec checkout, for example on Linux with logical CPU 2 available,

```sh
SPLOT_KERNEL=gdf/target/mixed/Ten taskset -c 2 cargo test --release --locked \
  -p splot-decode --lib kernel_timing_gdf -- --ignored --nocapture --test-threads=1
```

Use `SPLOT_KERNEL_LIST=1` to list matching cases without timing. Set `SPLOT_KERNEL_SMOKE=1` to execute each matching case once, including its preflight assertions. Omit
`SPLOT_KERNEL` to select all cases in a suite. For repeated
comparisons, build the same fixtures at both revisions. Copy the executable
reported by `cargo test --release --no-run` after each build. Then run

```sh
taskset -c 2 python3 scripts/compare-kernels.py ./before ./after \
  --test kernel_timing_gdf --case gdf/target/mixed/Ten --pairs 4
```

Use `--control --pairs 6` to interleave a second baseline in each round and print the observed A/A range alongside the change. With two binaries alone, the runner reverses the order every pair. A negative change means faster. The
range shows the observed paired changes. Inspect the distribution and repeat on
a quiet core if a difference is close to its variation. Multiple cases with a
common prefix let a change expose a tradeoff between short and full-width inputs.

To compare backend dispatch in one generic x86 test executable, pass that executable
as both arguments and use `--before-backend sse2 --after-backend avx2 --control`.
The corresponding fixture must honor `SPLOT_SIMD`. The encoder and core entropy
paths use their compile-time baseline. A v3 binary requires AVX2 wherever LLVM
chooses to use it, including in an optimized Rust reference.

### Native CPU time

On Unix, add `--cpu-time --calls N` to an exact-case comparison. The script
measures the child process's scheduled user and system CPU time for N and 2N
calls and divides the difference by N. Increase N until the extra work takes
at least 100 ms. The fixture should use one worker. Run the same executable on
both sides first to establish the noise for that case, then alternate baseline
and candidate on the same core. CPU time excludes time waiting to be scheduled.
Frequency changes, shared caches and a busy SMT sibling can still alter the
result. If the observed gain overlaps the control variation, report it as
inconclusive. Concurrent compiles and other measurements should finish before
collecting native timing.

### Fixed-work instruction counts

For Linux x86 builds with the existing `xtask/perf-client` built against
DynamoRIO, supply the client shared library. One exact case runs for N and 2N
calls in separate processes. The difference divided by N estimates dynamic
main-executable instructions per additional call, including loop overhead.
Library work outside the main executable is excluded by this client. Use the
same build flags and inputs, inspect repeated results, and check output parity.
This count measures work. Dependency chains, cache misses and instruction
throughput also affect elapsed time.

```sh
taskset -c 2 python3 scripts/compare-kernels.py ./before ./after \
  --test kernel_timing_gdf --case gdf/target/mixed/Ten/16x2 \
  --instructions "$DYNAMORIO_HOME/client/libsplotinscount.so" --calls 2048
```

For throughput, finish builds and other tests first. Run an identical-binary
A/A control on the same core and check its sibling's activity before interpreting
A/B wall-time differences. During this audit a saturated-host A/A comparison
ranged from −57% to +3%. Those intervals were excluded from speed claims.

## Entropy and decoder

Sources are relative to the owning crate's `src/`. A row names the dispatch
boundary or its inner operation. Inlined tap, load, store and shuffle helpers
are measured through their caller. The test selector for these two crates is
`kernel_timing_`. For correctness use `cargo test --release --locked -p
splot-core -p splot-decode --lib`. The table gives narrower test selectors.

| Kernel and source | Algorithm, width and storage assessment | Timing prefix | Correctness selector |
| --- | --- | --- | --- |
| CDF search and adaptation, core `symbol.rs` | One dependent range state per stream. At most eight 16-bit lanes hold a CDF row, including its non-probability entries. A second row cannot generally be evaluated before the previous symbol is known. Compare arities 3–8 with and without fused updates, and measure standalone row adaptation with alternating endpoint symbols. The direct search probes also exercise lane routines for small arities where AArch64 normally selects a word search. | `cdf/{search,adapt}/` | `trusted_word_and_lane_paths_match`, `read_trusted_matches_checked_reads` |
| CCSO, `filters/ccso.rs` | Interior classification uses saturated sample-width comparisons, byte-shuffle LUTs and a masked overlapping final span. Luma vs chroma changes the load stride. Band-only vs edge mode changes tap traffic. Compare both storage widths. | `ccso/` | `ccso_vector_rows_match_reference`, `ten_bit_vector_rows_match` |
| CDEF flat test and UV packing, `filters/cdef.rs` | The flat-window early exit depends on where a differing sample occurs. Chroma gathers interleave the two planes before filtering. The small window geometry constrains useful lanes. Reconstruction filtering itself has a separate probe. | `cdef/flat-window/`, `cdef/chroma-gather/` | `flat_window_spans`, `segment_path_matches_per_block` |
| Deblock edge decisions, `filters/deblock/edges.rs` | Sixteen 16-bit edge records fill AVX2. Byte shuffles select widths. Constant-qindex reuse and lookup of distinct qindexes are separate from the arithmetic probe, which starts with strengths in registers. The lookup probe measures a cached uniform group and groups with four or 32 distinct indices. Horizontal and vertical passes extract different flags. | `deblock/{decide-,strengths/}` | `lane_strengths_match`, `streamed_facts_direct_paint` |
| GDF, `filters/gdf_{simd,inlane}.rs` | Two 16-pixel rows share a padded source window. Class-specific weights, clip bounds and the packed tables are prepared per block. The direct comparison holds that setup constant. The tile case adds gradients, class selection, error lookup, residual write and reusable scratch. | `gdf/{target,portable}/`, `gdf/filter-run/` | `sixteen_lanes_match_scalar`, `filter_run_matches_scalar` |
| Chroma-from-luma, `prediction/chroma/{cfl,cfl_luma}.rs` | Downsampled luma uses i16 Q3 values. The two 64-element edge arrays cost 256 bytes together. Strided single and paired UV output exercise the specialized prediction paths. The paired implicit-alpha fixture checks both chroma models against the scalar edge calculation. The luma gather probe uses production’s three constant-filter 4:2:0 instantiations and runtime weights for 4:2:2 and 4:4:4. | `cfl/{single,pair,luma,implicit-alpha}/` | `cfl_predict_blocks_match_scalar`, `cfl_predict_pairs_match`, `cfl_block_luma_matches` |
| BAWP, `prediction/inter/bawp.rs` | Two arms each hold two 16-word arrays. Above masking and sum reductions fit 16-bit lanes. Product sums require 32 bits for ten-bit input. Timing starts after gathering the templates. | `bawp/stats/` | `bawp` |
| Compound blend, clip and wedge classification, `prediction/inter/{mc/blend,block/compound_path}.rs` | Four i32 blend lanes preserve signed prediction range, then two groups narrow to one eight-sample store. Wedge classifies a fixed 64-byte mask unit. Check small rows independently before widening both mask loads and arithmetic. | `compound/{weighted,clip,wedge-dominant}/` | `clipped_samples_match`, `compound_average`, `wedge` |
| Bilinear search windows, row SAD and TIP search, `prediction/inter/mc/refinemv.rs` | Rolling horizontally filtered rows feed the next vertical pass. Eight or twelve active SAD columns limit useful byte lanes. TIP sums six rows in i16 lanes then masks four inactive columns in the dot product. Center-only and neighbor-search costs differ. | `refinemv/{bilinear,sad,byte-sad}/`, `tip/{sad,neighbour-search}/` | `search_window_matches`, `unclamped_8x8_matches`, `refinemv` |
| Temporal projection, `prediction/inter/find_mv_stack/temporal/scan.rs` | Step 1 and step 2 deinterleave packed cell data differently. Projection expands sixteen saved bytes to sixteen i32 components, two physical AVX2 registers. The chunk probe includes the tracked and untracked lane calculations. The downstream scatter loop is outside the measurement. | `temporal/{deinterleave,project-component,chunk}/` | `chunk_lanes_match_the_scalar`, `lane_projection_matches_the_scalar` |
| TIP field preparation and hole fill, `prediction/inter/find_mv_stack/temporal/tip_field.rs` | Neighbor precedence makes raster order observable. Three fixed i32 planes keep presence and components together by lane. Both probes restore the input each call. Field preparation includes scaling, averaging and sampling-gap expansion for steps 1 and 2, with optional hole fill. | `tip/{hole-fill,prepare}-with-reset` | `vector_hole_fill_matches`, `tip_scaling_matches` |

Brace expressions in the tables abbreviate several labels. Pass one literal
substring to the filter. Backend selection in core `simd.rs` is infrastructure:
decoders resolve it at startup. The codec's default x86-64-v3 build selects AVX2
on the i7-12700H. Larger logical vectors split across registers. A generic
x86-64 build can exercise SSE2 on this processor. The native NEON and AVX-512
paths require other hardware.

The SIMD scope in `pipeline/mod.rs::row_scheduler` surrounds scheduled decode
work. Its body dispatches to the reconstruction and prediction kernels listed
above. Timing the scheduler as a single kernel would include unrelated work.
The `temporal/project-tracked-with-reset/128x16` fixture resets the reusable fields and measures the complete ordered row walk, including publication to projected cells and trajectory history. Both outputs are checked before timing.
The static source inventory also contains macro definitions and backend tokens.
Inlined helpers share their caller's machine code.
