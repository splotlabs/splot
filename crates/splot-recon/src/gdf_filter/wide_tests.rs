// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_backend::policy_and_backend;
use crate::kernel_timing::{
    Fixture, KernelSource, fingerprint, measure_case, selected_case, verify_case,
};
use std::hint::black_box;

const SEED: u32 = 0x475d_f021;
const INSET: usize = 8;
const ROW_STRIDE: usize = 16 + 2 * GDF_READ_RADIUS;
const SOURCE_LEN: usize = ROW_STRIDE * (2 + 2 * GDF_READ_RADIUS);
const ROW_OUTPUT: usize = 2 * (16 + 2 * INSET);
const TILE_WIDTH: usize = 64;
const TILE_HEIGHT: usize = 8;
const TILE_OUTPUT: usize = TILE_HEIGHT * (TILE_WIDTH + 2 * INSET);
const TILE_INPUT: usize = TILE_STRIDE * (TILE_HEIGHT + 2 * TAP_REACH);

#[repr(C, align(64))]
struct Aligned<T>(T);

pub(super) fn scalar_class(
    block: &GdfRunConfig,
    (bx, by): (usize, usize),
    sample: &impl Fn(isize, isize) -> i32,
) -> i32 {
    let alpha = &GDF_ALPHA[block.ref_dst_idx][block.qp_idx];
    let weight = &GDF_WEIGHT[block.ref_dst_idx][block.qp_idx];
    let mut strengths = [0u32; 4];
    for dy in 0..4isize {
        for dx in 0..4isize {
            let (px, py) = (bx as isize - 1 + dx, by as isize - 1 + dy);
            let center = sample(px, py);
            for (dir, (oy, ox)) in [(1isize, 0isize), (0, 1), (1, 1), (-1, 1)]
                .into_iter()
                .enumerate()
            {
                strengths[dir] +=
                    (2 * center - sample(px - ox, py - oy) - sample(px + ox, py + oy))
                        .unsigned_abs();
            }
        }
    }
    let cls = usize::from(strengths[0] <= strengths[1])
        | (usize::from(strengths[2] <= strengths[3]) << 1);
    let gbias: i32 = strengths
        .into_iter()
        .enumerate()
        .map(|(dir, val)| {
            let tap = GDF_COORDS.len() + dir;
            ((val >> 4) as i32).min(i32::from(alpha[tap][cls])) * i32::from(weight[2][tap][cls])
        })
        .sum();
    (gbias << 2) | cls as i32
}

pub(super) fn scalar_eval(
    block: &GdfRunConfig,
    (ox, oy): (usize, usize),
    class: i32,
    base: u16,
    sample: &impl Fn(isize, isize) -> i32,
) -> u16 {
    let (cls, gbias) = ((class & 3) as usize, class >> 2);
    let alpha = &GDF_ALPHA[block.ref_dst_idx][block.qp_idx];
    let weight = &GDF_WEIGHT[block.ref_dst_idx][block.qp_idx];
    let bias = GDF_BIAS[block.ref_dst_idx][block.qp_idx];
    let scale = if block.ref_dst_idx == GDF_INTRA_REF_DST {
        8
    } else {
        5
    };
    let (px, py) = (ox as isize, oy as isize);
    let center = sample(px, py);
    let mut acc = [0, 0, gbias];
    for (tap, &(dy, dx)) in GDF_COORDS.iter().enumerate() {
        let lim = i32::from(alpha[tap][cls]);
        let lo = (sample(px - dx, py - dy) - center).clamp(-lim, lim);
        let hi = (sample(px + dx, py + dy) - center).clamp(-lim, lim);
        let comb = (lo + hi).clamp(-512, 511);
        for (axis, total) in acc.iter_mut().enumerate() {
            *total += comb * i32::from(weight[axis][tap][cls]);
        }
    }
    let pos = acc
        .into_iter()
        .enumerate()
        .fold(0usize, |pos, (axis, val)| {
            let digit =
                round2_signed_i32((val + bias[axis]) * scale, 15).clamp(-scale, scale - 1) + scale;
            pos * (scale as usize * 2) + digit as usize
        });
    let err = i32::from(error_table(block).unwrap()[pos]);
    let res = round2_signed_i32(
        err * block.pix_scale,
        12 - u32::from(block.bit_depth.bits()),
    );
    (i32::from(base) + res).clamp(0, block.max_sample) as u16
}

fn initial_output<T: ReconSample, const N: usize>(block: &GdfRunConfig) -> Aligned<[T; N]> {
    Aligned(core::array::from_fn(|idx| {
        let sample = if (block.x..block.x + block.width).contains(&(idx % block.base_stride)) {
            (idx * 61 + SEED as usize) as u16 & block.bit_depth.max_sample()
        } else {
            0xa5
        };
        T::try_from_u16(sample).unwrap()
    }))
}

fn check_output<T: ReconSample>(actual: &[T], expected: &[u16], label: &str, imp: &str, pat: &str) {
    assert_eq!(actual.len(), expected.len());
    if let Some((idx, (got, want))) = actual
        .iter()
        .map(|val| val.to_u16())
        .zip(expected)
        .enumerate()
        .find(|(_, (got, want))| got != *want)
    {
        panic!("{label}, {imp}, {pat}, seed {SEED:#x}, sample {idx}: expected {want}, got {got}");
    }
}

fn challenge(samples: &mut [u16], max: u16, pat: &str) {
    let (mut state, last) = (SEED, samples.len() - 1);
    for (idx, sample) in samples.iter_mut().enumerate() {
        *sample = match pat {
            "random" => {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u16 & max
            }
            "extreme" => {
                if idx.is_multiple_of(2) {
                    max
                } else {
                    0
                }
            }
            "boundary" => {
                if idx == 0 || idx == last || idx.is_multiple_of(17) {
                    max
                } else {
                    max / 2
                }
            }
            _ => unreachable!(),
        };
    }
}

fn test_source(max_sample: u16, case: usize) -> Aligned<[u16; SOURCE_LEN]> {
    Aligned(core::array::from_fn(|idx| match case {
        1 => max_sample,
        3 => ((idx * 73 + idx / ROW_STRIDE * 29) % (usize::from(max_sample) + 1)) as u16,
        _ => {
            let depth = usize::from(max_sample) + 1;
            let spread = [9, 100, 256, 400, depth * 5 / 32, depth * 25 / 64][case - 4].min(depth);
            (usize::from(max_sample) / 3 + (idx * 73 + idx / ROW_STRIDE * 29) % spread) as u16
        }
    }))
}

fn test_block(
    width: usize,
    height: usize,
    base_stride: usize,
    bit_depth: BitDepth,
    ref_dst_idx: usize,
    qp_idx: usize,
) -> GdfRunConfig {
    GdfRunConfig {
        x: INSET,
        y: 0,
        width,
        height,
        frame_width: base_stride,
        base_stride,
        bit_depth,
        qp_idx,
        ref_dst_idx,
        pix_scale: 4,
        max_sample: i32::from(bit_depth.max_sample()),
    }
}

fn scalar_rows<T: ReconSample>(
    samples: &[u16],
    stride: usize,
    origin: (usize, usize),
    classes: &[i32],
    block: &GdfRunConfig,
    init: &[T],
) -> Vec<u16> {
    let sample = |px: isize, py: isize| i32::from(samples[py as usize * stride + px as usize]);
    let mut out: Vec<u16> = init.iter().map(|val| val.to_u16()).collect();
    for row in 0..block.height {
        for col in 0..block.width {
            let class = classes[(row / 2) * (block.width / 2) + col / 2];
            let idx = row * block.base_stride + block.x + col;
            out[idx] = scalar_eval(
                block,
                (origin.0 + col, origin.1 + row),
                class,
                out[idx],
                &sample,
            );
        }
    }
    out
}

fn tile_expected<T: ReconSample>(samples: &[u16], block: &GdfRunConfig, init: &[T]) -> Vec<u16> {
    let sample = |px: isize, py: isize| i32::from(samples[py as usize * TILE_STRIDE + px as usize]);
    let classes: Vec<_> = (0..block.height)
        .step_by(2)
        .flat_map(|by| (0..block.width).step_by(2).map(move |bx| (bx, by)))
        .map(|(bx, by)| scalar_class(block, (TAP_REACH + bx, TAP_REACH + by), &sample))
        .collect();
    scalar_rows(
        samples,
        TILE_STRIDE,
        (TAP_REACH, TAP_REACH),
        &classes,
        block,
        init,
    )
}

fn descriptor<T: ReconSample>(
    op: &str,
    block: &GdfRunConfig,
    (stride, src_off): (usize, usize),
    (pat, cls, state): (&str, &str, &str),
) -> String {
    format!(
        r#"{{"version":1,"operation":"{op}","bit_depth":{},"shape":[{},{}],"source_stride":{stride},"output_stride":{},"stride_unit":"samples","source_type":"u16","output_type":"{}","source_offset":{src_off},"output_offset":{},"offset_unit":"samples","alignment_bytes":64,"pattern":"{pat}","seed":{SEED},"classes":"{cls}","ref_dst_idx":{},"qp_idx":{},"pix_scale":{},"mutable_state":"{state}","cache_mode":"hot","blocks_per_call":1,"pixels_per_call":{},"parity":true}}"#,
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

fn row_window(samples: &[u16; SOURCE_LEN]) -> [&[u16; 28]; WINDOW_ROWS] {
    core::array::from_fn(|row| {
        samples[(row + 1) * ROW_STRIDE + 1..][..28]
            .try_into()
            .unwrap()
    })
}

fn measure_row<const RESET: bool, const NARROW: bool>(
    block: &GdfRunConfig,
    classes: &[i32; 8],
    samples: &Aligned<[u16; SOURCE_LEN]>,
    (pat, cls): (&str, &str),
    (label, workload, target): (&str, &str, bool),
) {
    if !selected_case(label) {
        return;
    }
    let (policy, resolved) = policy_and_backend();
    with_bound_rows(resolved.backend(), target, |name, kind, kernel| {
        let narrow;
        let imp = if RESET {
            "copy-only"
        } else if NARROW {
            narrow = format!("gdf.sym-rows-narrow.{name}");
            &narrow
        } else {
            name
        };
        let params = GdfSymParams::new(block);
        let initial = initial_output::<u16, ROW_OUTPUT>(block);
        let mut output = Aligned(initial.0);
        let run = |win: &[&[u16; 28]; WINDOW_ROWS], out: &mut [u16; ROW_OUTPUT]| {
            out.copy_from_slice(black_box(&initial.0)); // splot-copy-ok: kernel timing fixture reset
            if !RESET {
                let (top, bot) = out.split_at_mut(ROW_OUTPUT / 2);
                if NARROW {
                    sym_rows_narrow(
                        resolved.backend(),
                        black_box(&win.map(<[u16; 28]>::as_slice)),
                        0,
                        block.width,
                        [&mut top[INSET..], &mut bot[INSET..]],
                        black_box(classes),
                        block,
                        &params,
                    )
                    .unwrap();
                } else {
                    kernel(
                        black_box(win),
                        [
                            (&mut top[INSET..INSET + 16]).try_into().unwrap(),
                            (&mut bot[INSET..INSET + 16]).try_into().unwrap(),
                        ],
                        black_box(classes),
                        block,
                        &params,
                    );
                }
            }
            black_box(out);
        };
        let win = row_window(&samples.0);
        let desc = descriptor::<u16>(
            if RESET {
                "reset-output"
            } else {
                "gdf-sym-rows"
            },
            block,
            (ROW_STRIDE, ROW_STRIDE + 1),
            (pat, cls, "copy guarded u16 output per call"),
        );
        let fixture = Fixture {
            workload_id: workload,
            descriptor: &desc,
            input_fingerprint: fingerprint(
                samples
                    .0
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .chain(classes.iter().flat_map(|v| v.to_le_bytes()))
                    .chain(initial.0.iter().flat_map(|v| v.to_le_bytes())),
            ),
            implementation: imp,
            source: if RESET {
                KernelSource::Control
            } else if NARROW {
                KernelSource::Composite
            } else {
                kind
            },
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: NARROW,
        };
        if verify_case(label, &fixture, || {
            let mut src = Aligned(samples.0);
            for pat_name in ["measured", "random", "extreme", "boundary"] {
                if pat_name != "measured" {
                    challenge(&mut src.0, block.bit_depth.max_sample(), pat_name);
                }
                let expected = if RESET {
                    initial.0.to_vec() // splot-copy-ok: reset-only expected baseline
                } else {
                    scalar_rows(
                        &src.0,
                        ROW_STRIDE,
                        (GDF_READ_RADIUS, GDF_READ_RADIUS),
                        classes,
                        block,
                        &initial.0,
                    )
                };
                let win = row_window(&src.0);
                output.0.fill(u16::MAX);
                for _ in 0..2 {
                    run(&win, &mut output.0);
                    check_output(&output.0, &expected, label, imp, pat_name);
                }
            }
        }) {
            return;
        }
        measure_case(label, &fixture, || run(&win, black_box(&mut output.0)));
    });
}

fn scratch_bytes(scratch: &ClassScratch) -> impl Iterator<Item = u8> + '_ {
    let key = scratch
        .table_key
        .into_iter()
        .flat_map(|(ref_idx, qp_idx, scale, depth)| {
            (ref_idx as u64)
                .to_le_bytes()
                .into_iter()
                .chain((qp_idx as u64).to_le_bytes())
                .chain(scale.to_le_bytes())
                .chain([depth.bits()])
        });
    scratch
        .grads
        .iter()
        .flat_map(|chunk| chunk.0)
        .flatten()
        .flat_map(u16::to_le_bytes)
        .chain(
            scratch
                .errors
                .iter()
                .chain(&scratch.table)
                .map(|&v| v as u8),
        )
        .chain(key)
}

fn tile_case<T: GdfSample + ReconSample>(depth: BitDepth, width: usize, cold: bool) {
    let suffix = if cold { "/init-table" } else { "" };
    let (label, reset_label) = (
        format!("gdf/filter-run/{depth:?}/{width}x8{suffix}"),
        format!("gdf/reset-filter-run/{depth:?}/{width}x8{suffix}"),
    );
    if !selected_case(&label) && (cold || !selected_case(&reset_label)) {
        return;
    }
    let block = test_block(width, TILE_HEIGHT, TILE_WIDTH + 2 * INSET, depth, 1, 2);
    let params = RunParams::new(&block);
    let tile = Aligned::<[u16; TILE_INPUT]>(core::array::from_fn(|i| {
        (i * 73 + 37) as u16 & depth.max_sample()
    }));
    let initial = initial_output::<T, TILE_OUTPUT>(&block);
    let mut output = Aligned(initial.0);
    let mut scratch = ClassScratch {
        grads: vec![GradChunk::default(); 2 * ((width >> 1).div_ceil(8) + 1)],
        errors: vec![0; 2 * width.next_multiple_of(16)],
        ..Default::default()
    };
    let (policy, resolved) = policy_and_backend();
    let run = |src: &[u16], out: &mut [T], sc: &mut ClassScratch| {
        out.copy_from_slice(black_box(&initial.0)); // splot-copy-ok: kernel timing fixture reset
        if cold {
            sc.table_key = None;
        }
        filter_run(
            resolved.backend(),
            black_box(src),
            (&block, &params),
            black_box(out),
            sc,
        )
    };
    run(&tile.0, &mut output.0, &mut scratch).unwrap();
    for reset_only in [false, true] {
        let lbl = if reset_only { &reset_label } else { &label };
        if (reset_only && cold) || !selected_case(lbl) {
            continue;
        }
        with_bound_rows(resolved.backend(), true, |rows, _, _| {
            let name = format!("gdf.filter-run.{rows}");
            let imp = if reset_only { "copy-only" } else { &name };
            let state = format!(
                "copy guarded {} output per call, {}",
                T::TYPE_NAME,
                if cold {
                    "invalidate and rebuild preallocated table per call"
                } else {
                    "reuse warm scratch"
                }
            );
            let desc = descriptor::<T>(
                if reset_only {
                    "reset-filter-run"
                } else {
                    "filter-run"
                },
                &block,
                (TILE_STRIDE, 0),
                ("linear-modulo", "from band gradients", &state),
            );
            if cold {
                scratch.table_key = None;
            }
            let fixture = Fixture {
                workload_id: lbl,
                descriptor: &desc,
                input_fingerprint: fingerprint(
                    tile.0
                        .iter()
                        .flat_map(|v| v.to_le_bytes())
                        .chain(initial.0.iter().flat_map(|v| v.to_u16().to_le_bytes()))
                        .chain(scratch_bytes(&scratch)),
                ),
                implementation: imp,
                source: if reset_only {
                    KernelSource::Control
                } else {
                    KernelSource::Composite
                },
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: !reset_only,
            };
            if verify_case(lbl, &fixture, || {
                let mut samples = Aligned(tile.0);
                for pat in ["measured", "random", "extreme", "boundary"] {
                    if pat != "measured" {
                        challenge(&mut samples.0, depth.max_sample(), pat);
                    }
                    if reset_only {
                        output.0.fill(T::default());
                        output.0.copy_from_slice(&initial.0); // splot-copy-ok: reset-only verify
                        let expected: Vec<_> = initial.0.iter().map(|v| v.to_u16()).collect();
                        check_output(&output.0, &expected, lbl, imp, pat);
                    } else {
                        let expected = tile_expected(&samples.0, &block, &initial.0);
                        let errs = &GDF_INTER_ERROR[block.ref_dst_idx - 1][block.qp_idx];
                        if cold {
                            scratch.table[..errs.len()].fill(i8::MIN);
                        }
                        run(&samples.0, &mut output.0, &mut scratch).unwrap();
                        if cold {
                            assert_eq!(scratch.table.len(), 1 << 16);
                            for (idx, &val) in scratch.table.iter().enumerate() {
                                let res = round2_signed_i32(
                                    errs.get(idx).copied().unwrap_or(0) * block.pix_scale,
                                    12 - u32::from(depth.bits()),
                                );
                                assert_eq!(i32::from(val), res, "{lbl} residual table entry {idx}");
                            }
                            assert_eq!(
                                scratch.table_key,
                                Some((block.ref_dst_idx, block.qp_idx, block.pix_scale, depth))
                            );
                        }
                        let prev: Vec<_> = scratch_bytes(&scratch).collect();
                        for _ in 0..2 {
                            run(&samples.0, &mut output.0, &mut scratch).unwrap();
                            check_output(&output.0, &expected, lbl, imp, pat);
                            assert!(scratch_bytes(&scratch).eq(prev.iter().copied()));
                        }
                    }
                }
            }) {
                return;
            }
            measure_case(lbl, &fixture, || {
                if reset_only {
                    output.0.copy_from_slice(black_box(&initial.0)); // splot-copy-ok: reset-only timing
                    black_box(&mut output.0);
                } else {
                    black_box(run(&tile.0, &mut output.0, &mut scratch));
                }
            });
        });
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_gdf() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        for (case, spread, pat) in [
            (3, "", "full-range"),
            (9, "/range-400", "mid-range"),
            (8, "/range-160", "narrow-range"),
            (1, "/flat", "flat"),
        ] {
            let samples = test_source(depth.max_sample(), case);
            for (table, (ref_idx, qp_idx)) in [("", (1, 2)), ("/table-2-5", (2, 5))] {
                let block = test_block(16, 2, 16 + 2 * INSET, depth, ref_idx, qp_idx);
                for (cls, indices) in [("uniform", [0i32; 8]), ("mixed", [0, 1, 2, 3, 3, 2, 1, 0])]
                {
                    let suffix = format!("{cls}/{depth:?}/16x2{table}{spread}");
                    let classes = indices.map(|ci| (381 << 2) | ci);
                    if cls == "mixed" && table.is_empty() && case == 3 {
                        let label = format!("gdf/narrow/{depth:?}/6x2");
                        measure_row::<false, true>(
                            &GdfRunConfig { width: 6, ..block },
                            &classes,
                            &samples,
                            (pat, cls),
                            (&label, &label, true),
                        );
                    }
                    if cls == "uniform" && table.is_empty() && case == 1 {
                        let qp_idx = (0..GDF_ALPHA[0].len())
                            .find(|&qp| {
                                GdfSymParams::new(&GdfRunConfig {
                                    qp_idx: qp,
                                    ..block
                                })
                                .keeps_flat()
                            })
                            .unwrap();
                        let label = format!("gdf/target/{depth:?}/flat-keep/16x2");
                        measure_row::<false, false>(
                            &GdfRunConfig { qp_idx, ..block },
                            &[0; 8],
                            &samples,
                            ("flat-zero-gradient", cls),
                            (&label, &label, true),
                        );
                    }
                    for name in ["target", "portable", "reset"] {
                        let label = format!("gdf/{name}/{suffix}");
                        if name == "reset" {
                            measure_row::<true, false>(
                                &block,
                                &classes,
                                &samples,
                                (pat, cls),
                                (&label, &label, false),
                            );
                        } else {
                            measure_row::<false, false>(
                                &block,
                                &classes,
                                &samples,
                                (pat, cls),
                                (&label, &format!("gdf/{suffix}"), name == "target"),
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_gdf_tile() {
    for (width, cold) in [(TILE_WIDTH, false), (22, false), (TILE_WIDTH, true)] {
        tile_case::<u8>(BitDepth::Eight, width, cold);
        tile_case::<u16>(BitDepth::Ten, width, cold);
    }
}
