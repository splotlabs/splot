// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use fearless_simd::{SimdBase, u16x8};
use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};

const GUARD: u16 = 165;
type Selection = (SimdPolicy, ResolvedBackend);

fn fixture<'a>(
    (policy, resolved): Selection,
    label: &'a str,
    descriptor: &'a str,
    input_fingerprint: u64,
    implementation: &'a str,
    source: KernelSource<'a>,
) -> Fixture<'a> {
    Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation,
        source,
        production_dispatch: true,
    }
}

fn generic_source(isa: &str) -> KernelSource<'_> {
    if isa == "fallback" {
        KernelSource::Scalar
    } else {
        KernelSource::GenericSimd(isa)
    }
}

fn bilinear<T: ReconSample>(
    pixels: &[T],
    params: &SubpelPredictParams,
    column: usize,
    row: usize,
) -> u16 {
    let (left, top) = (
        (params.start_x >> 10) + column as i32,
        (params.start_y >> 10) + row as i32,
    );
    let [horizontal_phase, vertical_phase] =
        [params.start_x, params.start_y].map(|start| ((start >> 6) & 15) as u32);
    let at = |x: i32, y: i32| {
        let x = x.clamp(params.first_x, params.last_x) as usize;
        let y = y.clamp(params.first_y, params.last_y) as usize;
        u32::from(pixels[y * 64 + x].to_u16())
    };
    let horizontal = |y| at(left, y) * (16 - horizontal_phase) + at(left + 1, y) * horizontal_phase;
    ((horizontal(top) * (16 - vertical_phase) + horizontal(top + 1) * vertical_phase + 128) >> 8)
        as u16
}

fn search_oracle(windows: &[[u16; REFINEMV_SEARCH_AREA]; 2], size: usize, shift: u8) -> (i32, i32) {
    let sad = |(dy, dx): (i32, i32)| {
        let start = |dy, dx| ((2 + dy) * size as i32 + 2 + dx) as usize;
        let [a, b] = [start(dy, dx), start(-dy, -dx)];
        (0..size - 4)
            .step_by(2)
            .flat_map(|y| {
                (0..size - 4).map(move |x| {
                    let offset = y * size + x;
                    u32::from(windows[0][a + offset].abs_diff(windows[1][b + offset]))
                })
            })
            .sum::<u32>()
            >> shift
    };
    let (dy, dx) = REFINEMV_NEIGHBORS
        .into_iter()
        .min_by_key(|&offset| sad(offset))
        .unwrap();
    (dx, dy)
}

pub(super) fn refinement<T: ReconSample>(selection: Selection, depth: BitDepth) {
    let backend = selection.1.backend();
    let isa = backend.kind().as_str();
    let pixels = samples::<T>(depth);
    let view = PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap();
    let guard = T::try_from_u16(GUARD).unwrap();
    let input = fingerprint(pixels.iter().flat_map(|x| x.to_u16().to_le_bytes()));
    let byte = depth == BitDepth::Eight;
    let p = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        ..predict_params(depth, 16)
    };
    for size in [16, 24] {
        let near = SubpelPredictParams {
            w: size,
            h: size,
            first_x: 13,
            first_y: 13,
            last_x: 11 + size as i32,
            last_y: 11 + size as i32,
            ..p
        };
        let far = SubpelPredictParams {
            start_x: near.start_x + 256,
            ..near
        };
        for (case, other, centre) in [("search", far, false), ("centre", near, true)] {
            let label = format!("refinemv/{}/{case}{size}", depth.bits());
            if !selected_case(&label) {
                continue;
            }
            let params = [near, other];
            let [x0, x1] = params.map(|p| p.start_x);
            let last = near.last_x;
            let storage = if byte { "u8" } else { "u16" };
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{size},{size}],"seed":{SAMPLE_SEED},"stride":64,"source_shape":[64,64],"storage":"{storage}","positions_q10":[[{x0},12928],[{x1},12928]],"clip":[13,13,{last},{last}],"allow_center":{centre},"guard":{GUARD},"window_capacity":{REFINEMV_SEARCH_AREA}}}"#,
                depth.bits(),
            );
            let implementation = format!("refinemv.{storage}.windows-{case}.{isa}");
            let fixture = fixture(
                selection,
                &label,
                &descriptor,
                input,
                &implementation,
                KernelSource::Composite,
            );
            let mut output = ([[guard; REFINEMV_SEARCH_AREA]; 2], None);
            checked_case(
                &label,
                &fixture,
                &mut output,
                |(windows, delta)| {
                    let [first, second] = windows;
                    *delta = black_box(refinemv_search_windows_with(
                        backend,
                        black_box([&view; 2]),
                        [&params[0], &params[1]],
                        centre,
                        depth,
                        [first, second],
                    ));
                },
                |(windows, delta), ()| {
                    let mut expected = [[GUARD; REFINEMV_SEARCH_AREA]; 2];
                    for (dst, p) in expected.iter_mut().zip(params) {
                        let (inset, extent) = if centre && !byte {
                            (2, size - 2)
                        } else {
                            (0, size)
                        };
                        let end_y = if centre && !byte { extent } else { size - 1 };
                        for y in inset..end_y {
                            for x in inset..extent {
                                dst[y * size + x] = bilinear(&pixels, &p, x, y);
                            }
                        }
                    }
                    for (got, want) in windows.iter().zip(&expected) {
                        check_samples(&label, got, want);
                    }
                    let want = if centre {
                        (0, 0)
                    } else {
                        search_oracle(&expected, size, depth.bits() - 8)
                    };
                    assert_eq!(*delta, Some(want), "{label}");
                },
            );
        }
        if byte {
            let n = size - 4;
            let label = format!("refinemv/8/sad{n}");
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{n},{n}],"seed":{SAMPLE_SEED},"stride":64,"source_shape":[64,64],"starts":[[12,12],[13,13]],"row_step":2,"pixels_per_call":{}}}"#,
                n * n / 2
            );
            let implementation = format!("refinemv.byte.area-sad.{isa}");
            let fixture = fixture(
                selection,
                &label,
                &descriptor,
                input,
                &implementation,
                generic_source(isa),
            );
            let mut output = None;
            checked_case(
                &label,
                &fixture,
                &mut output,
                |output| {
                    *output = black_box(refinemv_area_sad_u8_with(
                        backend,
                        black_box([&view; 2]),
                        [[12, 12], [13, 13]],
                        [n, n],
                    ));
                },
                |output, ()| {
                    let want = (0..n)
                        .step_by(2)
                        .flat_map(|y| (0..n).map(move |x| (x, y)))
                        .map(|(x, y)| {
                            let at = (12 + y) * 64 + 12 + x;
                            u32::from(pixels[at].to_u16().abs_diff(pixels[at + 65].to_u16()))
                        })
                        .sum();
                    assert_eq!(*output, Some(want), "{label}");
                },
            );
        }
    }
    tip(selection, depth, &pixels, input, p, &view);
}

fn tip<T: ReconSample>(
    selection: Selection,
    depth: BitDepth,
    pixels: &[T],
    input: u64,
    p: SubpelPredictParams,
    view: &PlaneSlice<'_, T>,
) {
    let backend = selection.1.backend();
    let isa = backend.kind().as_str();
    const STRIDE: usize = 15;
    const AREA: usize = 12 * STRIDE + 2;
    let label = format!("tip/{}/overlap-12x12-pair", depth.bits());
    if selected_case(&label) {
        let first = SubpelPredictParams { w: 12, h: 12, ..p };
        let second = SubpelPredictParams {
            start_x: p.start_x + (8 << 10),
            ..first
        };
        let [first_x, second_x] = [first.start_x, second.start_x];
        let y = first.start_y;
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[12,12],"seed":{SAMPLE_SEED},"source_shape":[64,64],"stride":64,"output_stride":{STRIDE},"output_offset":1,"output_storage":"u16","positions_q10":[[{first_x},{y}],[{second_x},{y}]],"initial_carry":"empty-or-nonadjacent","guard":{GUARD},"pixels_per_call":288}}"#,
            depth.bits()
        );
        let implementation = format!("tip.overlap.prepared-pair.{isa}");
        let fixture = fixture(
            selection,
            &label,
            &descriptor,
            input,
            &implementation,
            KernelSource::Composite,
        );
        let mut output = ([[GUARD; AREA]; 2], BilinearOverlapCarry::<T>::default());
        checked_case(
            &label,
            &fixture,
            &mut output,
            |(outputs, carry)| {
                for (p, dst) in [first, second].into_iter().zip(outputs) {
                    assert!(
                        subpel_predict_12x12_bilinear_overlap_into_with(
                            backend,
                            view,
                            &p,
                            black_box(&mut dst[1..]),
                            STRIDE,
                            carry
                        )
                        .unwrap()
                    );
                }
            },
            |(outputs, _), ()| {
                let reference = |p: &SubpelPredictParams| {
                    let mut expected = [GUARD; AREA];
                    for y in 0..12 {
                        for x in 0..12 {
                            expected[1 + y * STRIDE + x] = bilinear(pixels, p, x, y);
                        }
                    }
                    expected
                };
                assert_eq!(outputs[0], reference(&first), "{label}, first block");
                let expected = reference(&second);
                assert_eq!(outputs[1], expected, "{label}, adjacent block");
            },
        );
    }
    let label = format!("tip/{}/blend-prepared-rows", depth.bits());
    if !selected_case(&label) {
        return;
    }
    let rows: [[u16; 8]; 2] =
        core::array::from_fn(|r| core::array::from_fn(|x| 16 * pixels[r * 64 + x].to_u16()));
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[8,1],"seed":{SAMPLE_SEED},"phase":11,"input":"two-q4-rows","pixels_per_call":8}}"#,
        depth.bits()
    );
    let implementation = format!("tip.blend-u{}.{}", depth.bits(), isa);
    let source = if depth == BitDepth::Ten && isa == "neon" {
        KernelSource::NativeSimd(isa)
    } else {
        generic_source(isa)
    };
    let fixture = fixture(
        selection,
        &label,
        &descriptor,
        fingerprint(rows.iter().flatten().flat_map(|v| v.to_le_bytes())),
        &implementation,
        source,
    );
    let mut output = [0; 8];
    checked_case(
        &label,
        &fixture,
        &mut output,
        |output| {
            *output = splot_core::with_simd!(backend, simd => {
                let [a,b] = black_box(rows).map(|row| u16x8::load_array(simd, row));
                bilinear_blend_rows::<_, T>(a, b, black_box(11)).to_array()
            });
        },
        |output, ()| {
            assert_eq!(
                *output,
                core::array::from_fn(|i| ((u32::from(rows[0][i]) * 5
                    + u32::from(rows[1][i]) * 11
                    + 128)
                    >> 8) as u16)
            );
        },
    );
}
