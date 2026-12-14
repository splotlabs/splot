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

fn initial_output<T: ReconSample, const N: usize>(block: &GdfRunConfig) -> Aligned<[T; N]> {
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

fn check_output<T: ReconSample>(actual: &[T], expected: &[u16], label: &str, imp: &str, pat: &str) {
    assert_eq!(actual.len(), expected.len());
    if let Some((i, (got, want))) = actual
        .iter()
        .map(|x| x.to_u16())
        .zip(expected)
        .enumerate()
        .find(|(_, (g, w))| g != *w)
    {
        panic!("{label}, {imp}, {pat}, seed {SEED:#x}, sample {i}: expected {want}, got {got}");
    }
}

fn challenge(samples: &mut [u16], max: u16, pat: &str) {
    let (mut state, last) = (SEED, samples.len() - 1);
    for (i, s) in samples.iter_mut().enumerate() {
        *s = match pat {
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

fn test_source(max_sample: u16, case: usize) -> Aligned<[u16; SOURCE_LEN]> {
    Aligned(core::array::from_fn(|i| match case {
        1 => max_sample,
        3 => ((i * 73 + i / ROW_STRIDE * 29) % (usize::from(max_sample) + 1)) as u16,
        _ => {
            let depth = usize::from(max_sample) + 1;
            let spread = [9, 100, 256, 400, depth * 5 / 32, depth * 25 / 64][case - 4].min(depth);
            (usize::from(max_sample) / 3 + (i * 73 + i / ROW_STRIDE * 29) % spread) as u16
        }
    }))
}

fn test_block(
    width: usize,
    height: usize,
    base_stride: usize,
    bit_depth: BitDepth,
    r: usize,
    q: usize,
) -> GdfRunConfig {
    GdfRunConfig {
        x: INSET,
        y: 0,
        width,
        height,
        frame_width: base_stride,
        base_stride,
        bit_depth,
        qp_idx: q,
        ref_dst_idx: r,
        pix_scale: 4,
        max_sample: i32::from(bit_depth.max_sample()),
    }
}

fn scalar_sample(
    samples: &[u16],
    stride: usize,
    (ox, oy): (usize, usize),
    block: &GdfRunConfig,
    class: i32,
    base: u16,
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
    let c = i32::from(samples[oy * stride + ox]);
    let mut acc = [0, 0, gbias];
    for (k, &(dy, dx)) in GDF_COORDS.iter().enumerate() {
        let a = i32::from(alpha[k][cls]);
        let lo = (i32::from(
            samples[(oy as isize - dy) as usize * stride + (ox as isize - dx) as usize],
        ) - c)
            .clamp(-a, a);
        let hi = (i32::from(
            samples[(oy as isize + dy) as usize * stride + (ox as isize + dx) as usize],
        ) - c)
            .clamp(-a, a);
        let comb = (lo + hi).clamp(-512, 511);
        for (i, t) in acc.iter_mut().enumerate() {
            *t += comb * i32::from(weight[i][k][cls]);
        }
    }
    let mut pos = 0usize;
    for (i, v) in acc.into_iter().enumerate() {
        let d = round2_signed_i32((v + bias[i]) * scale, 15).clamp(-scale, scale - 1) + scale;
        pos = pos * (scale as usize * 2) + d as usize;
    }
    let err = i32::from(error_table(block).unwrap()[pos]);
    let res = round2_signed_i32(
        err * block.pix_scale,
        12 - u32::from(block.bit_depth.bits()),
    );
    (i32::from(base) + res).clamp(0, block.max_sample) as u16
}

fn scalar_rows<T: ReconSample>(
    samples: &[u16],
    stride: usize,
    origin: (usize, usize),
    classes: &[i32],
    block: &GdfRunConfig,
    init: &[T],
) -> Vec<u16> {
    let mut out: Vec<u16> = init.iter().map(|x| x.to_u16()).collect();
    for r in 0..block.height {
        for c in 0..block.width {
            let class = classes[(r / 2) * (block.width / 2) + c / 2];
            let idx = r * block.base_stride + block.x + c;
            out[idx] = scalar_sample(
                samples,
                stride,
                (origin.0 + c, origin.1 + r),
                block,
                class,
                out[idx],
            );
        }
    }
    out
}

fn tile_expected<T: ReconSample>(samples: &[u16], block: &GdfRunConfig, init: &[T]) -> Vec<u16> {
    let alpha = &GDF_ALPHA[block.ref_dst_idx][block.qp_idx];
    let weight = &GDF_WEIGHT[block.ref_dst_idx][block.qp_idx];
    let mut classes = Vec::with_capacity((block.height / 2) * (block.width / 2));
    for by in (0..block.height).step_by(2) {
        for bx in (0..block.width).step_by(2) {
            let mut s = [0u32; 4];
            for dy in 0..4usize {
                for dx in 0..4usize {
                    let (px, py) = (TAP_REACH + bx + dx - 1, TAP_REACH + by + dy - 1);
                    let c = i32::from(samples[py * TILE_STRIDE + px]);
                    for (d, (oy, ox)) in [(1isize, 0isize), (0, 1), (1, 1), (-1, 1)]
                        .into_iter()
                        .enumerate()
                    {
                        let a = i32::from(
                            samples[(py as isize - oy) as usize * TILE_STRIDE
                                + (px as isize - ox) as usize],
                        );
                        let b = i32::from(
                            samples[(py as isize + oy) as usize * TILE_STRIDE
                                + (px as isize + ox) as usize],
                        );
                        s[d] += (2 * c - a - b).unsigned_abs();
                    }
                }
            }
            let cls = usize::from(s[0] <= s[1]) | (usize::from(s[2] <= s[3]) << 1);
            let mut gbias = 0i32;
            for (d, v) in s.into_iter().enumerate() {
                let k = GDF_COORDS.len() + d;
                gbias +=
                    ((v >> 4) as i32).min(i32::from(alpha[k][cls])) * i32::from(weight[2][k][cls]);
            }
            classes.push((gbias << 2) | cls as i32);
        }
    }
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
    stride: usize,
    src_off: usize,
    pat: &str,
    cls: &str,
    state: &str,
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
    core::array::from_fn(|r| {
        let start = (r + 1) * ROW_STRIDE + 1;
        samples[start..start + 28].try_into().unwrap()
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
                let (a, b) = out.split_at_mut(ROW_OUTPUT / 2);
                if NARROW {
                    let rows = win.map(<[u16; 28]>::as_slice);
                    sym_rows_narrow(
                        resolved.backend(),
                        black_box(&rows),
                        0,
                        block.width,
                        [&mut a[INSET..], &mut b[INSET..]],
                        black_box(classes),
                        block,
                        &params,
                    )
                    .unwrap();
                } else {
                    let a_arr: &mut [u16; 16] = (&mut a[INSET..INSET + 16]).try_into().unwrap();
                    let b_arr: &mut [u16; 16] = (&mut b[INSET..INSET + 16]).try_into().unwrap();
                    kernel(
                        black_box(win),
                        [a_arr, b_arr],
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
            ROW_STRIDE,
            ROW_STRIDE + 1,
            pat,
            cls,
            "copy guarded u16 output per call",
        );
        let fixture = Fixture {
            workload_id: workload,
            descriptor: &desc,
            input_fingerprint: fingerprint(
                samples
                    .0
                    .iter()
                    .flat_map(|x| x.to_le_bytes())
                    .chain(classes.iter().flat_map(|x| x.to_le_bytes()))
                    .chain(initial.0.iter().flat_map(|x| x.to_le_bytes())),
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
            let mut s = Aligned(samples.0);
            for p in ["measured", "random", "extreme", "boundary"] {
                if p != "measured" {
                    challenge(&mut s.0, block.bit_depth.max_sample(), p);
                }
                let expected = if RESET {
                    initial.0.to_vec() // splot-copy-ok: reset-only expected baseline
                } else {
                    scalar_rows(
                        &s.0,
                        ROW_STRIDE,
                        (GDF_READ_RADIUS, GDF_READ_RADIUS),
                        classes,
                        block,
                        &initial.0,
                    )
                };
                let w = row_window(&s.0);
                output.0.fill(u16::MAX);
                for _ in 0..2 {
                    run(&w, &mut output.0);
                    check_output(&output.0, &expected, label, imp, p);
                }
            }
        }) {
            return;
        }
        measure_case(label, &fixture, || run(&win, black_box(&mut output.0)));
    });
}

fn scratch_bytes(scratch: &ClassScratch) -> impl Iterator<Item = u8> + '_ {
    let key = scratch.table_key.into_iter().flat_map(|(r, q, s, d)| {
        (r as u64)
            .to_le_bytes()
            .into_iter()
            .chain((q as u64).to_le_bytes())
            .chain(s.to_le_bytes())
            .chain([d.bits()])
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

fn tile_case<T: GdfSample + ReconSample>(depth: BitDepth, width: usize, cold: bool) {
    let suffix = if cold { "/init-table" } else { "" };
    let label = format!("gdf/filter-run/{depth:?}/{width}x8{suffix}");
    let reset_label = format!("gdf/reset-filter-run/{depth:?}/{width}x8{suffix}");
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
        grads: vec![Default::default(); 2 * ((width >> 1).div_ceil(8) + 1)],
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
        if reset_only && cold {
            continue;
        }
        let label = if reset_only { &reset_label } else { &label };
        if !selected_case(label) {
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
                TILE_STRIDE,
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
                descriptor: &desc,
                input_fingerprint: fingerprint(
                    tile.0
                        .iter()
                        .flat_map(|x| x.to_le_bytes())
                        .chain(initial.0.iter().flat_map(|x| x.to_u16().to_le_bytes()))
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
            if verify_case(label, &fixture, || {
                let mut samples = Aligned(tile.0);
                for pat in ["measured", "random", "extreme", "boundary"] {
                    if pat != "measured" {
                        challenge(&mut samples.0, depth.max_sample(), pat);
                    }
                    if reset_only {
                        output.0.fill(T::default());
                        output.0.copy_from_slice(&initial.0); // splot-copy-ok: reset-only verify
                        let expected: Vec<_> = initial.0.iter().map(|x| x.to_u16()).collect();
                        check_output(&output.0, &expected, label, imp, pat);
                    } else {
                        let expected = tile_expected(&samples.0, &block, &initial.0);
                        let errs = &GDF_INTER_ERROR[block.ref_dst_idx - 1][block.qp_idx];
                        if cold {
                            scratch.table[..errs.len()].fill(i8::MIN);
                        }
                        run(&samples.0, &mut output.0, &mut scratch).unwrap();
                        if cold {
                            assert_eq!(scratch.table.len(), 1 << 16);
                            for (i, &v) in scratch.table.iter().enumerate() {
                                let res = round2_signed_i32(
                                    errs.get(i).copied().unwrap_or(0) * block.pix_scale,
                                    12 - u32::from(depth.bits()),
                                );
                                assert_eq!(i32::from(v), res, "{label} residual table entry {i}");
                            }
                            assert_eq!(
                                scratch.table_key,
                                Some((block.ref_dst_idx, block.qp_idx, block.pix_scale, depth))
                            );
                        }
                        let prev: Vec<_> = scratch_bytes(&scratch).collect();
                        for _ in 0..2 {
                            run(&samples.0, &mut output.0, &mut scratch).unwrap();
                            check_output(&output.0, &expected, label, imp, pat);
                            assert!(scratch_bytes(&scratch).eq(prev.iter().copied()));
                        }
                    }
                }
            }) {
                return;
            }
            if reset_only {
                measure_case(label, &fixture, || {
                    output.0.copy_from_slice(black_box(&initial.0)); // splot-copy-ok: reset-only timing
                    black_box(&mut output.0);
                });
            } else {
                measure_case(label, &fixture, || {
                    black_box(run(&tile.0, &mut output.0, &mut scratch));
                });
            }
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
            for (table, (r, q)) in [("", (1, 2)), ("/table-2-5", (2, 5))] {
                let block = test_block(16, 2, 16 + 2 * INSET, depth, r, q);
                for (cls, indices) in [("uniform", [0i32; 8]), ("mixed", [0, 1, 2, 3, 3, 2, 1, 0])]
                {
                    let suffix = format!("{cls}/{depth:?}/16x2{table}{spread}");
                    let classes = indices.map(|c| (381 << 2) | c);
                    if cls == "mixed" && table.is_empty() && case == 3 {
                        let narrow = GdfRunConfig { width: 6, ..block };
                        let label = format!("gdf/narrow/{depth:?}/6x2");
                        measure_row::<false, true>(
                            &narrow,
                            &classes,
                            &samples,
                            (pat, cls),
                            (&label, &label, true),
                        );
                    }
                    if cls == "uniform" && table.is_empty() && case == 1 {
                        let mut flat = block;
                        flat.qp_idx = (0..GDF_ALPHA[0].len())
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
                            &flat,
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
