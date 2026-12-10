// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_backend::policy_and_backend;
use crate::kernel_timing::{Fixture, fingerprint, measure_case, selected_case, verify_case};
use std::hint::black_box;

const SEED: u32 = 0x475d_f021;
const INSET: usize = 8;

#[repr(C, align(64))]
struct Aligned<T>(T);

fn initial_output<T: ReconSample, const N: usize>(block: &GdfBlock) -> Aligned<[T; N]> {
    Aligned(core::array::from_fn(|i| {
        let col = i % block.base_stride;
        let sample = if (block.x..block.x + block.width).contains(&col) {
            (i * 61 + SEED as usize) as u16 & block.bit_depth.max_sample()
        } else {
            0xa5
        };
        T::try_from_u16(sample).unwrap()
    }))
}

fn check_output<T: ReconSample>(
    actual: &[T],
    expected: &[u16],
    label: &str,
    implementation: &str,
    pattern: &str,
) {
    assert_eq!(actual.len(), expected.len());
    if let Some((index, (got, want))) = actual
        .iter()
        .map(|x| x.to_u16())
        .zip(expected)
        .enumerate()
        .find(|(_, (got, want))| got != *want)
    {
        panic!(
            "{label}, {implementation}, {pattern}, seed {SEED:#x}, sample {index}: expected {want}, got {got}"
        );
    }
}

fn challenge(samples: &mut [u16], max: u16, pattern: &str) {
    let mut state = SEED;
    let last = samples.len() - 1;
    for (i, sample) in samples.iter_mut().enumerate() {
        *sample = match pattern {
            "random" => {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u16 & max
            }
            "extreme" => {
                if i % 2 == 0 {
                    max
                } else {
                    0
                }
            }
            "boundary" => {
                if i == 0 || i == last || i % 17 == 0 {
                    max
                } else {
                    max / 2
                }
            }
            _ => unreachable!(),
        };
    }
}

fn descriptor<T: ReconSample>(
    operation: &str,
    block: &GdfBlock,
    stride: usize,
    source_offset: usize,
    pattern: &str,
    class: &str,
    state: &str,
) -> String {
    format!(
        r#"{{"version":1,"operation":"{operation}","bit_depth":{},"shape":[{},{}],"source_stride":{stride},"output_stride":{},"stride_unit":"samples","source_type":"u16","output_type":"{}","source_offset":{source_offset},"output_offset":{},"offset_unit":"samples","alignment_bytes":64,"pattern":"{pattern}","seed":{SEED},"classes":"{class}","ref_dst_idx":{},"qp_idx":{},"pix_scale":{},"mutable_state":"{state}","cache_mode":"hot","blocks_per_call":1,"pixels_per_call":{},"parity":true}}"#,
        block.bit_depth.bits(),
        block.width,
        block.height,
        block.base_stride,
        T::TYPE_NAME,
        block.x,
        block.ref_dst_idx,
        block.qp_idx,
        block.pix_scale,
        block.width * block.height,
    )
}

const ROW_STRIDE: usize = 16 + 2 * GDF_READ_RADIUS;
const SOURCE_LEN: usize = ROW_STRIDE * (2 + 2 * GDF_READ_RADIUS);
const ROW_OUTPUT: usize = 2 * (16 + 2 * INSET);

struct RowFixture<'a> {
    block: GdfBlock,
    classes: [GdfClass; 8],
    samples: &'a Aligned<[u16; SOURCE_LEN]>,
    pattern: &'a str,
    class: &'a str,
}

impl RowFixture<'_> {
    fn measure<const RESET_ONLY: bool>(&self, label: &str, workload: &str, target: bool) {
        self.measure_width::<RESET_ONLY, false>(label, workload, target);
    }

    fn measure_width<const RESET_ONLY: bool, const NARROW: bool>(
        &self,
        label: &str,
        workload: &str,
        target: bool,
    ) {
        if !selected_case(label) {
            return;
        }
        let (policy, resolved) = policy_and_backend();
        simd::with_bound_rows(resolved.backend(), target, |implementation, kernel| {
            let route;
            let implementation = if RESET_ONLY {
                "copy-only"
            } else if NARROW {
                route = format!("gdf.sym-rows-narrow.{implementation}");
                &route
            } else if self.pattern == "flat-zero-gradient" {
                assert!(GdfSymParams::new(&self.block).keeps_flat());
                route = format!("{implementation}.flat-keep");
                &route
            } else {
                implementation
            };
            let block = &self.block;
            let params = GdfSymParams::new(block);
            let initial = initial_output::<u16, ROW_OUTPUT>(block);
            let mut output = Aligned(initial.0);
            let run = |window: &[&[u16; 28]; WINDOW_ROWS], output: &mut [u16; ROW_OUTPUT]| {
                output.copy_from_slice(black_box(&initial.0));
                if !RESET_ONLY {
                    let (a, b) = output.split_at_mut(ROW_OUTPUT / 2);
                    if NARROW {
                        let rows = window.map(<[u16; 28]>::as_slice);
                        simd::sym_rows_narrow(
                            resolved.backend(),
                            black_box(&rows),
                            0,
                            block.width,
                            [&mut a[INSET..], &mut b[INSET..]],
                            black_box(&self.classes),
                            block,
                            &params,
                        )
                        .unwrap();
                    } else {
                        kernel(
                            black_box(window),
                            output_pair(a, b, INSET).unwrap(),
                            black_box(&self.classes),
                            block,
                            &params,
                        );
                    }
                }
                black_box(output);
            };

            let source = GdfSource {
                samples: &self.samples.0,
                stride: ROW_STRIDE,
                origin_x: 0,
                origin_y: 0,
            };
            let rows = source_rows(&source, ORIGIN, 28).unwrap();
            let window = window_at(&rows, 0).unwrap();
            let descriptor = descriptor::<u16>(
                if RESET_ONLY {
                    "reset-output"
                } else {
                    "gdf-sym-rows"
                },
                block,
                ROW_STRIDE,
                ROW_STRIDE + 1,
                self.pattern,
                self.class,
                "copy guarded u16 output per call",
            );
            let fixture = Fixture {
                workload_id: workload,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(
                    self.samples
                        .0
                        .iter()
                        .flat_map(|x| x.to_le_bytes())
                        .chain(self.classes.iter().flat_map(|x| x.0.to_le_bytes()))
                        .chain(initial.0.iter().flat_map(|x| x.to_le_bytes())),
                ),
                implementation,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: NARROW,
            };
            if verify_case(label, &fixture, || {
                let mut samples = Aligned(self.samples.0);
                for pattern in ["measured", "random", "extreme", "boundary"] {
                    if pattern != "measured" {
                        challenge(&mut samples.0, block.bit_depth.max_sample(), pattern);
                    }
                    let source = GdfSource {
                        samples: &samples.0,
                        stride: ROW_STRIDE,
                        origin_x: 0,
                        origin_y: 0,
                    };
                    let expected = if RESET_ONLY {
                        initial.0.to_vec()
                    } else {
                        scalar_output(&source, ORIGIN, &self.classes, block, &initial.0)
                    };
                    let rows = source_rows(&source, ORIGIN, 28).unwrap();
                    let window = window_at(&rows, 0).unwrap();
                    output.0.fill(u16::MAX);
                    for _ in 0..2 {
                        run(&window, &mut output.0);
                        check_output(&output.0, &expected, label, implementation, pattern);
                    }
                }
            }) {
                return;
            }
            measure_case(label, Some(&fixture), || {
                run(&window, black_box(&mut output.0));
            });
        });
    }
}

pub(super) fn rows() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        for (case, spread, pattern) in [
            (3, "", "full-range"),
            (8, "/range-160", "narrow-range"),
            (1, "/flat", "flat"),
        ] {
            let (samples, _) = test_source(16, depth.max_sample(), case);
            let samples = Aligned(samples.try_into().unwrap());
            for (table, (reference, qp)) in [("", (1, 2)), ("/table-2-5", (2, 5))] {
                let block = GdfBlock {
                    x: INSET,
                    base_stride: 16 + 2 * INSET,
                    frame_width: 16 + 2 * INSET,
                    ..test_block(16, depth, reference, qp)
                };
                for (class, indices) in [("uniform", [0; 8]), ("mixed", [0, 1, 2, 3, 3, 2, 1, 0])] {
                    let suffix = format!("{class}/{depth:?}/16x2{table}{spread}");
                    let fixture = RowFixture {
                        block,
                        classes: indices.map(|c| GdfClass::new(c, 381)),
                        samples: &samples,
                        pattern,
                        class,
                    };
                    if class == "mixed" && table.is_empty() && case == 3 {
                        let narrow = RowFixture {
                            block: GdfBlock { width: 6, ..block },
                            ..fixture
                        };
                        let label = format!("gdf/narrow/{depth:?}/6x2");
                        narrow.measure_width::<false, true>(&label, &label, true);
                    }
                    if class == "uniform" && table.is_empty() && case == 1 {
                        let mut flat = RowFixture {
                            classes: [GdfClass::new(0, 0); 8],
                            pattern: "flat-zero-gradient",
                            ..fixture
                        };
                        flat.block.qp_idx = (0..GDF_ALPHA[0].len())
                            .find(|&qp| {
                                GdfSymParams::new(&GdfBlock {
                                    qp_idx: qp,
                                    ..block
                                })
                                .keeps_flat()
                            })
                            .unwrap();
                        let label = format!("gdf/target/{depth:?}/flat-keep/16x2");
                        flat.measure::<false>(&label, &label, true);
                    }
                    for name in ["target", "portable", "reset"] {
                        let label = format!("gdf/{name}/{suffix}");
                        if name == "reset" {
                            fixture.measure::<true>(&label, &label, false);
                        } else {
                            fixture.measure::<false>(
                                &label,
                                &format!("gdf/{suffix}"),
                                name == "target",
                            );
                        }
                    }
                }
            }
        }
    }
}

const TILE_WIDTH: usize = 64;
const TILE_HEIGHT: usize = 8;
const TILE_OUTPUT: usize = TILE_HEIGHT * (TILE_WIDTH + 2 * INSET);
const TILE_INPUT: usize = simd::TILE_STRIDE * (TILE_HEIGHT + 2 * TAP_REACH);

fn tile_expected<T: ReconSample>(samples: &[u16], block: &GdfBlock, initial: &[T]) -> Vec<u16> {
    let source = GdfSource {
        samples,
        stride: simd::TILE_STRIDE,
        origin_x: 0,
        origin_y: 0,
    };
    let origin = (TAP_REACH, TAP_REACH);
    let mut grad = Vec::new();
    let mut classes = Vec::new();
    band_gradients(
        &source,
        origin,
        block.height + 2,
        block.width + 2,
        &mut grad,
    )
    .unwrap();
    band_classes(&grad, block.width + 2, block, &mut classes).unwrap();
    scalar_output(&source, origin, &classes, block, initial)
}

fn scratch_bytes(scratch: &simd::ClassScratch) -> impl Iterator<Item = u8> + '_ {
    let key = scratch
        .table_key
        .into_iter()
        .flat_map(|(reference, qp, scale, depth)| {
            (reference as u64)
                .to_le_bytes()
                .into_iter()
                .chain((qp as u64).to_le_bytes())
                .chain(scale.to_le_bytes())
                .chain([depth.bits()])
        });
    scratch
        .grads
        .iter()
        .flatten()
        .flatten()
        .flat_map(|x| x.to_le_bytes())
        .chain(
            scratch
                .errors
                .iter()
                .chain(&scratch.table)
                .map(|&x| x as u8),
        )
        .chain(key)
}

pub(super) fn tile<T: simd::GdfSample + ReconSample>(depth: BitDepth) {
    for (width, cold) in [(TILE_WIDTH, false), (22, false), (TILE_WIDTH, true)] {
        tile_case::<T>(depth, width, cold);
    }
}

fn tile_case<T: simd::GdfSample + ReconSample>(depth: BitDepth, width: usize, cold: bool) {
    let suffix = if cold { "/init-table" } else { "" };
    let label = format!("gdf/filter-run/{depth:?}/{width}x8{suffix}");
    let reset_label = format!("gdf/reset-filter-run/{depth:?}/{width}x8{suffix}");
    if !selected_case(&label) && (cold || !selected_case(&reset_label)) {
        return;
    }
    let block = GdfBlock {
        x: INSET,
        height: TILE_HEIGHT,
        frame_height: TILE_HEIGHT,
        frame_width: TILE_WIDTH + 2 * INSET,
        base_stride: TILE_WIDTH + 2 * INSET,
        ..test_block(width, depth, 1, 2)
    };
    let params = simd::RunParams::new(&block);
    let tile = Aligned::<[u16; TILE_INPUT]>(core::array::from_fn(|i| {
        (i * 73 + 37) as u16 & depth.max_sample()
    }));
    let initial = initial_output::<T, TILE_OUTPUT>(&block);
    let mut output = Aligned(initial.0);
    let mut scratch = simd::ClassScratch {
        grads: vec![Default::default(); 2 * simd::ClassScratch::chunks(width / 2)],
        errors: vec![0; 2 * simd::ClassScratch::error_row(width)],
        ..Default::default()
    };
    let (policy, resolved) = policy_and_backend();
    let run = |source: &[u16], output: &mut [T], scratch: &mut simd::ClassScratch| {
        output.copy_from_slice(black_box(&initial.0));
        if cold {
            scratch.table_key = None;
        }
        simd::filter_run(
            resolved.backend(),
            black_box(source),
            (&block, &params),
            black_box(output),
            scratch,
        )
    };
    run(&tile.0, &mut output.0, &mut scratch).unwrap();
    for reset_only in [false, true] {
        if reset_only && cold {
            continue;
        }
        let operation = if reset_only {
            "reset-filter-run"
        } else {
            "filter-run"
        };
        let label = if reset_only { &reset_label } else { &label };
        if !selected_case(label) {
            continue;
        }
        simd::with_bound_rows(resolved.backend(), true, |rows, _| {
            let route;
            let implementation = if reset_only {
                "copy-only"
            } else if cold {
                route = format!("{rows}.init-table");
                &route
            } else if !width.is_multiple_of(16) {
                route = format!("{rows}.narrow-tail");
                &route
            } else {
                rows
            };
            let table_state = if cold {
                "invalidate and rebuild preallocated table per call"
            } else {
                "reuse warm scratch"
            };
            let state = format!(
                "copy guarded {} output per call, {table_state}",
                T::TYPE_NAME
            );
            let descriptor = descriptor::<T>(
                operation,
                &block,
                simd::TILE_STRIDE,
                0,
                "linear-modulo",
                "from band gradients",
                &state,
            );
            if cold {
                scratch.table_key = None;
            }
            let fixture = Fixture {
                workload_id: label,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(
                    tile.0
                        .iter()
                        .flat_map(|x| x.to_le_bytes())
                        .chain(initial.0.iter().flat_map(|x| x.to_u16().to_le_bytes()))
                        .chain(scratch_bytes(&scratch)),
                ),
                implementation,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: !reset_only,
            };
            if verify_case(label, &fixture, || {
                let mut samples = Aligned(tile.0);
                for pattern in ["measured", "random", "extreme", "boundary"] {
                    if pattern != "measured" {
                        challenge(&mut samples.0, depth.max_sample(), pattern);
                    }
                    if reset_only {
                        output.0.fill(T::default());
                        output.0.copy_from_slice(&initial.0);
                        let expected: Vec<_> = initial.0.iter().map(|x| x.to_u16()).collect();
                        check_output(&output.0, &expected, label, implementation, pattern);
                    } else {
                        let expected = tile_expected(&samples.0, &block, &initial.0);
                        let errors = &GDF_INTER_ERROR[block.ref_dst_idx - 1][block.qp_idx];
                        if cold {
                            scratch.table[..errors.len()].fill(i8::MIN);
                        }
                        run(&samples.0, &mut output.0, &mut scratch).unwrap();
                        if cold {
                            assert_eq!(scratch.table.len(), 1 << 16);
                            for (i, &value) in scratch.table.iter().enumerate() {
                                let error = errors.get(i).copied().unwrap_or(0);
                                let residual = round2_signed_i32(
                                    error * block.pix_scale,
                                    12 - u32::from(depth.bits()),
                                );
                                assert_eq!(
                                    i32::from(value),
                                    residual,
                                    "{label} residual table entry {i}"
                                );
                            }
                            assert_eq!(
                                scratch.table_key,
                                Some((block.ref_dst_idx, block.qp_idx, block.pix_scale, depth))
                            );
                        }
                        let previous: Vec<_> = scratch_bytes(&scratch).collect();
                        for _ in 0..2 {
                            run(&samples.0, &mut output.0, &mut scratch).unwrap();
                            check_output(&output.0, &expected, label, implementation, pattern);
                            if let Some((i, (got, want))) = scratch_bytes(&scratch)
                                .zip(&previous)
                                .enumerate()
                                .find(|(_, (a, b))| a != *b)
                            {
                                panic!(
                                    "{label}, {implementation}, {pattern}, seed {SEED:#x}, scratch byte {i}: expected {want}, got {got}"
                                );
                            }
                        }
                    }
                }
            }) {
                return;
            }
            if reset_only {
                measure_case(label, Some(&fixture), || {
                    output.0.copy_from_slice(black_box(&initial.0));
                    black_box(&mut output.0);
                });
            } else {
                measure_case(label, Some(&fixture), || {
                    black_box(run(&tile.0, &mut output.0, &mut scratch));
                });
            }
        });
    }
}

#[test]
#[should_panic(expected = "sample 8: expected 10, got 11")]
fn parity_detects_a_corrupt_sample() {
    let expected = [10_u16; ROW_OUTPUT];
    let mut actual = expected;
    actual[INSET] += 1;
    check_output(&actual, &expected, "fault injection", "fault", "measured");
}

#[test]
#[should_panic(expected = "sample 7: expected 165, got 166")]
fn parity_detects_a_corrupt_guard() {
    let expected = [0xa5_u16; ROW_OUTPUT];
    let mut actual = expected;
    actual[INSET - 1] += 1;
    check_output(&actual, &expected, "fault injection", "fault", "measured");
}
