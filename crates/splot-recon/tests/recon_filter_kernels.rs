// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Isolated reconstruction throughput fixtures. Run in release mode with one test thread.
#![cfg(test)]

#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;

#[path = "recon_filter_kernels/workspace.rs"]
mod workspace;

#[path = "recon_filter_kernels/atlas_shrink.rs"]
mod atlas_shrink;

#[path = "recon_filter_kernels/surface_fixture.rs"]
mod surface_fixture;
use surface_fixture::{nearest, qualify, sample_bytes};

use std::hint::black_box;

use kernel_timing::{KernelSource, measure};
use splot_core::simd::ResolvedBackend;

#[path = "../../../tests/perf/kernel_backend.rs"]
mod common;
use splot_recon::*;

fn samples<T: ReconSample>(len: usize, depth: BitDepth) -> Vec<T> {
    let mut state = 0x9835_67abu32;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            T::try_from_u16((state >> 16) as u16 & depth.max_sample()).unwrap()
        })
        .collect()
}

fn prime_output<T: ReconSample>(out: &mut [T], expected: &[u16]) {
    assert_eq!(out.len(), expected.len());
    for (sample, &value) in out.iter_mut().zip(expected) {
        *sample = T::try_from_u16(value ^ 1).unwrap();
    }
}

fn check_output<T: ReconSample>(out: &[T], expected: &[u16]) {
    assert_eq!(out.len(), expected.len());
    for (&sample, &value) in out.iter().zip(expected) {
        assert_eq!(sample.to_u16(), value);
    }
}

fn restore_samples<T: Copy>(out: &mut [T], original: &[T]) {
    black_box(out).copy_from_slice(black_box(original));
}

fn measure_warm_scratch(label: &str, mut run: impl FnMut()) {
    run();
    measure(label, run);
}

/// The in-place IBP, average and edge filter cases include a copy of the original
/// samples. The `restore_samples` selector measures that copy at the same length.
fn intra<T: ReconSample + SummedSample + AtlasSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    log: u8,
) {
    let backend = host.backend();
    let kernels = KernelSelection::of(host);
    let size = IntraRectBlockSize::new(log, log).unwrap();
    let w = size.width();
    let n = w * w;
    let input = samples::<T>(n + 16, depth);
    let left = &input[..w];
    let above = &input[w..2 * w];
    let mut out = vec![T::default(); n];
    let colors = std::array::from_fn(|i| input[i].to_u16());
    let map: Vec<_> = input[..n].iter().map(|x| (x.to_u16() & 7) as u8).collect();
    let label = |name| format!("recon/{name}/{}bit/{w}x{w}", depth.bits());
    macro_rules! time {
        ($name:expr, $body:expr) => {
            measure(&label($name), || {
                black_box($body);
            });
        };
    }
    time!(
        "paeth",
        predict_intra_paeth_rect_into_with(
            backend,
            kernels,
            depth,
            size,
            IntraPaethEdges::new(left, above, input[0]),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    time!(
        "smooth",
        predict_intra_smooth_rect_into_with(
            backend,
            depth,
            size,
            IntraSmoothMode::Smooth,
            IntraSmoothEdges::new(&input[..=w], &input[w..=2 * w]),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    time!(
        "palette",
        predict_intra_palette_into_with(backend, kernels, &colors, &map, black_box(&mut out))
            .unwrap()
    );
    time!(
        "ibp_dc",
        predict_intra_ibp_dc_rect_into_with(
            backend,
            depth,
            size,
            IntraDcEdges::both(left, above),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    let primary = &input[7..7 + n];
    measure(&label("ibp_dr"), || {
        restore_samples(&mut out, primary);
        apply_ibp_dr_blend_rect_with(backend, size, 45, black_box(&mut out), &input[..n]).unwrap();
    });
    time!(
        "dip",
        predict_intra_dip_rect_into_with(
            backend,
            depth,
            size,
            0,
            false,
            IntraDipEdges::new(left, above, input[0]),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    time!(
        "directional",
        predict_intra_directional_angle_rect_into_with(
            backend,
            depth,
            size,
            IntraDirectionalAngle::D67,
            IntraDirectionalAngleEdges::above(&input[..2 * w]),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    time!(
        "directional_idif",
        predict_intra_directional_angle_rect_one_sided_idif_into_with(
            backend,
            depth,
            size,
            IntraDirectionalAngle::D67,
            IntraDirectionalAngleIdifEdges::above(&input[..2 * w + 4]),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    let diagonal = &input[..2 * w];
    let mut padded_diagonal = vec![diagonal[0]; 2];
    padded_diagonal.extend_from_slice(diagonal);
    padded_diagonal.extend_from_slice(&[diagonal[2 * w - 1]; 2]);
    let expected: Vec<_> = (0..n)
        .map(|i| diagonal[1 + i / w + i % w].to_u16())
        .collect();
    for idif in [false, true] {
        let run = |out: &mut [T]| {
            if idif {
                predict_intra_directional_angle_rect_one_sided_idif_into_with(
                    backend,
                    depth,
                    size,
                    IntraDirectionalAngle::D45,
                    IntraDirectionalAngleIdifEdges::above(&padded_diagonal),
                    out,
                    w,
                )
                .unwrap();
            } else {
                predict_intra_directional_angle_rect_into_with(
                    backend,
                    depth,
                    size,
                    IntraDirectionalAngle::D45,
                    IntraDirectionalAngleEdges::above(diagonal),
                    out,
                    w,
                )
                .unwrap();
            }
        };
        prime_output(&mut out, &expected);
        run(&mut out);
        check_output(&out, &expected);
        let name = if idif {
            "directional_d45_idif"
        } else {
            "directional_d45"
        };
        measure(&label(name), || run(black_box(&mut out)));
    }
    time!(
        "middle",
        predict_intra_middle_directional_angle_rect_into_with(
            backend,
            depth,
            size,
            IntraMiddleDirectionalAngle::D113,
            IntraMiddleDirectionalAngleEdges::both(&input[..=w], &input[w..=2 * w]),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    time!(
        "middle_idif",
        predict_intra_middle_directional_angle_rect_idif_into_with(
            backend,
            depth,
            size,
            IntraMiddleDirectionalAngle::D113,
            IntraMiddleDirectionalAngleIdifEdges::both(&input[..w + 4], &input[w..2 * w + 4]),
            black_box(&mut out),
            w
        )
        .unwrap()
    );
    measure(&label("average"), || {
        restore_samples(&mut out, primary);
        average_intra_predictions_with(backend, black_box(&mut out), &input[..n]).unwrap();
    });
    let edge = &mut out[..w];
    measure(&label("edge_filter"), || {
        restore_samples(edge, above);
        apply_intra_edge_filter_with(backend, black_box(&mut *edge), w, 2).unwrap();
    });
    for (name, decimate) in [("sum", false), ("sum_every_second", true)] {
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"samples":{w},"every_second":{decimate}}}"#,
            depth.bits()
        );
        qualify(
            host,
            &label(name),
            &descriptor,
            sample_bytes(left),
            (
                "sample.sum",
                KernelSource::GenericSimd(backend.kind().as_str()),
                true,
            ),
            &mut 0,
            |sum| *sum = black_box(sum_samples_with(backend, black_box(left), decimate)),
            |sum| {
                assert_eq!(
                    *sum,
                    left.iter()
                        .step_by(1 + usize::from(decimate))
                        .map(|&v| u32::from(v.to_u16()))
                        .sum()
                );
            },
        );
    }
    let residual: Vec<_> = input[..n]
        .iter()
        .map(|v| i32::from(v.to_u16()) - 128)
        .collect();
    residual_case(host, depth, &label("add_residual"), &input[..n], &residual);
    let alpha: Vec<_> = input[..n].iter().map(|v| v.to_u16() as u8).collect();
    nearest(
        host,
        depth,
        &label("atlas_resize"),
        &input[..n / 2],
        0,
        n as u32,
        0,
        1,
        n,
    );
    let mask: Vec<_> = alpha.iter().map(|v| v & 63).collect();
    let preds: Vec<_> = input.iter().map(|v| i32::from(v.to_u16()) * 16).collect();
    let planes = [&preds[..n], &preds[7..7 + n]];
    time!(
        "mask_wide",
        blend_mask_wide_with(
            backend,
            black_box(&mut out),
            w,
            planes,
            &mask,
            (w, w),
            depth
        )
    );
    time!(
        "diff_wide",
        blend_diff_weighted_wide_with(
            backend,
            black_box(&mut out),
            w,
            planes,
            (w, w),
            (false, depth),
            None
        )
    );
    if let Some(bytes) = T::u8_slice_mut(&mut out) {
        let preds: Vec<_> = preds.iter().map(|&v| v as i16).collect();
        let planes = [&preds[..n], &preds[7..7 + n]];
        time!(
            "mask_u8",
            blend_mask_u8_with(backend, black_box(bytes), w, planes, &mask, (w, w))
        );
        time!(
            "diff_u8",
            blend_diff_weighted_u8_with(backend, black_box(bytes), w, planes, (w, w), false, None)
        );
    }
    let q3: Vec<_> = input.iter().map(|v| (v.to_u16() * 8) as i16).collect();
    let edge = MhccpEdge {
        linear: &q3[..w],
        centre: &q3[1..=w],
    };
    let target: Vec<_> = input[..w].iter().map(|v| v.to_u16()).collect();
    time!(
        "mhccp_derive",
        derive_mhccp_params_with(
            backend,
            black_box([edge; 2]),
            [[target.as_slice(); 2]; 2],
            depth
        )
    );
    let linear = &q3[..n];
    let centre = &q3[1..=n];
    let narrow = [1 << 15, -(1 << 14), 1 << 15];
    let wide_coeff = 1 << (29 - depth.bits());
    let wide = [wide_coeff, -wide_coeff, 1 << 15];
    let second = [-(1 << 15), 1 << 16, 1 << 16];
    let second_predictor = MhccpPredictor::new(second, depth);
    let mut v_out = vec![T::default(); n];
    let expected = |params: [i32; 3]| {
        let mid = 1 << (depth.bits() - 1);
        linear
            .iter()
            .zip(centre)
            .map(|(&linear, &centre)| {
                let centre = i32::from(centre >> 3);
                let square = (centre * centre + mid) >> depth.bits();
                let terms = [i32::from(linear >> 3), square, mid];
                let expected = params.into_iter().zip(terms).fold(0_i32, |sum, (p, term)| {
                    sum.saturating_add(mul_fixed32_adapt(p, term, MHCCP_BITS))
                });
                expected.clamp(0, i32::from(depth.max_sample())) as u16
            })
            .collect::<Vec<_>>()
    };
    let expected_v = expected(second);
    for (params, single_label, pair_label) in [
        (narrow, "mhccp_predict", "mhccp_predict_pair"),
        (wide, "mhccp_predict_wide", "mhccp_predict_pair_wide"),
    ] {
        let predictor = MhccpPredictor::new(params, depth);
        let single = |out: &mut [T]| {
            assert!(predictor.predict_block_with(backend, linear, centre, w, out, w));
        };
        let expected_u = expected(params);
        prime_output(&mut out, &expected_u);
        single(&mut out);
        check_output(&out, &expected_u);
        measure(&label(single_label), || single(black_box(&mut out)));
        let pair = |u: &mut [T], v: &mut [T]| {
            assert!(MhccpPredictor::predict_planes_with(
                backend,
                [&predictor, &second_predictor],
                linear,
                centre,
                w,
                [(u, w), (v, w)],
            ));
        };
        prime_output(&mut out, &expected_u);
        prime_output(&mut v_out, &expected_v);
        pair(&mut out, &mut v_out);
        check_output(&out, &expected_u);
        check_output(&v_out, &expected_v);
        measure(&label(pair_label), || {
            pair(black_box(&mut out), black_box(&mut v_out));
        });
    }
}

fn residual_case<T: ReconSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    label: &str,
    prediction: &[T],
    residual: &[i32],
) {
    let count = prediction.len();
    let max = depth.max_sample();
    let guard = T::try_from_u16(max).unwrap();
    let mut out = vec![guard; count + 2];
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"samples":{count},"output_offset_samples":1,"output_guard":{max}}}"#,
        depth.bits()
    );
    let implementation = if T::u8_slice(prediction).is_some() {
        ("residual.add.bytes", KernelSource::Composite, true)
    } else {
        (
            "residual.add.words",
            KernelSource::GenericSimd(host.backend().kind().as_str()),
            true,
        )
    };
    qualify(
        host,
        label,
        &descriptor,
        sample_bytes(prediction).chain(residual.iter().flat_map(|v| v.to_le_bytes())),
        implementation,
        &mut out,
        |out| {
            reconstruct_add_residual_with(
                host.backend(),
                black_box(prediction),
                black_box(residual),
                depth,
                &mut out[1..=count],
            )
            .unwrap();
        },
        |out| {
            assert_eq!(out[0].to_u16(), max);
            assert_eq!(out[count + 1].to_u16(), max);
            for (i, (&prediction, &delta)) in prediction.iter().zip(residual).enumerate() {
                let expected =
                    (i64::from(prediction.to_u16()) + i64::from(delta)).clamp(0, i64::from(max));
                assert_eq!(i64::from(out[i + 1].to_u16()), expected);
            }
        },
    );
}

/// Atlas alpha includes restoring the original canvas each call. The `restore_samples`
/// case measures the matching copy for every row, edge and predictor length.
fn atlas<T: AtlasSample>(host: ResolvedBackend, depth: BitDepth) {
    for width in [7, 8, 15, 16, 17, 64, 255, 256, 1920] {
        let texture = samples::<T>(width, depth);
        let canvas: Vec<_> = texture.iter().rev().copied().collect();
        let guard = T::try_from_u16(depth.max_sample()).unwrap();
        let mut out = vec![guard; width + 2];
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"samples":{width},"output_offset_samples":1,"output_guard":{},"reset":"copy"}}"#,
            depth.bits(),
            guard.to_u16()
        );
        qualify(
            host,
            &format!("recon/restore_samples/{}bit/{width}", depth.bits()),
            &descriptor,
            sample_bytes(&canvas),
            ("copy-only", KernelSource::Control, false),
            &mut out,
            |out| restore_samples(&mut out[1..=width], &canvas),
            |out| {
                assert!(
                    out[1..=width]
                        .iter()
                        .zip(&canvas)
                        .all(|(value, wanted)| value.to_u16() == wanted.to_u16())
                );
                assert_eq!(out[0].to_u16(), guard.to_u16());
                assert_eq!(out[width + 1].to_u16(), guard.to_u16());
            },
        );
        let alpha8 = samples::<u8>(width, BitDepth::Eight);
        let alpha10 = samples::<u16>(width, BitDepth::Ten);
        for (bits, alpha) in [
            (8, AtlasAlphaRow::Eight(&alpha8)),
            (10, AtlasAlphaRow::Ten(&alpha10)),
        ] {
            let alpha_word = |i| {
                if bits == 8 {
                    u16::from(alpha8[i])
                } else {
                    alpha10[i]
                }
            };
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"alpha_depth":{bits},"samples":{width},"output_offset_samples":1,"output_guard":{},"reset":"copy"}}"#,
                depth.bits(),
                guard.to_u16()
            );
            qualify(
                host,
                &format!("recon/atlas_alpha/{}bit/alpha{bits}/{width}", depth.bits()),
                &descriptor,
                sample_bytes(&canvas)
                    .chain(sample_bytes(&texture))
                    .chain((0..width).flat_map(|i| alpha_word(i).to_le_bytes())),
                (
                    if bits == 8 {
                        "atlas.blend.alpha-byte"
                    } else {
                        "atlas.blend.alpha-word"
                    },
                    KernelSource::Composite,
                    true,
                ),
                &mut out,
                |out| {
                    let output = &mut out[1..=width];
                    restore_samples(output, &canvas);
                    T::blend_atlas_row(
                        host.backend(),
                        output,
                        black_box(&texture),
                        black_box(alpha),
                    )
                    .unwrap();
                },
                |out| {
                    let denominator = 1u32 << bits;
                    for i in 0..width {
                        let a = u32::from(alpha_word(i));
                        let bg = u32::from(canvas[i].to_u16());
                        let fg = u32::from(texture[i].to_u16());
                        let expected =
                            ((denominator - a) * bg + a * fg + denominator / 2) / denominator;
                        assert_eq!(u32::from(out[i + 1].to_u16()), expected);
                    }
                    assert_eq!(out[0].to_u16(), guard.to_u16());
                    assert_eq!(out[width + 1].to_u16(), guard.to_u16());
                },
            );
        }
    }
    for (width, offset, first, count) in [
        (65, 0, 0, 32),
        (65, 0, 3, 31),
        (6, 1, 1, 3),
        (16, 1, 1, 8),
        (1920, 0, 0, 960),
    ] {
        let input = samples::<T>(offset + width, depth);
        let label = format!(
            "recon/atlas_deinterleave/{}bit/first{first}/{count}",
            depth.bits()
        );
        nearest(
            host,
            depth,
            &label,
            &input,
            offset,
            width as u32,
            first,
            2,
            count,
        );
    }
    let input = samples::<T>(1920, depth);
    let label = format!("recon/atlas_copy/{}bit/first1/1919", depth.bits());
    nearest(host, depth, &label, &input, 0, 1920, 1, 1, 1919);
}

fn atlas_enlargement<T: AtlasSample>(host: ResolvedBackend, depth: BitDepth) {
    let source = samples::<T>(960, depth);
    for (width, first, count) in [
        (1920u32, 0u32, 7usize),
        (1920, 0, 8),
        (1920, 0, 9),
        (1920, 1, 7),
        (1920, 1, 8),
        (1920, 1, 9),
        (1920, 0, 1920),
        (1920, 1, 1919),
        (1921, 1, 1919),
    ] {
        let label = format!(
            "recon/atlas_enlarge/{}bit/960to{width}/first{first}/{count}",
            depth.bits()
        );
        nearest(host, depth, &label, &source, 0, width, first, 1, count);
    }
}

fn filtering<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let backend = host.backend();
    let input = samples::<T>(64 * 64, depth);
    let mut out = vec![T::default(); 64 * 64];
    let label = |name: &str| format!("recon/{name}/{}bit", depth.bits());
    let shift = u32::from(depth.bits() - 8);
    let pad = std::array::from_fn(|i| input[i].to_u16());
    measure(&label("cdef_direction/8x8"), || {
        black_box(cdef_direction_padded_with(backend, black_box(&pad), shift));
    });
    let filter = CdefBlockFilter {
        pri_str: 6 << shift,
        sec_str: 2 << shift,
        damping: 4 + shift as i32,
        dir: 3,
        coeff_shift: shift,
    };
    for boundary in [false, true] {
        let mut pad = pad;
        if boundary {
            pad[..2 * CDEF_PADDED_SIDE].fill(CDEF_UNAVAILABLE);
        }
        let call = if boundary {
            cdef_filter_block_boundary_to_valid_stride_with
        } else {
            cdef_filter_block_interior_to_valid_stride_with
        };
        measure(
            &label(if boundary {
                "cdef_boundary/8x8"
            } else {
                "cdef_interior/8x8"
            }),
            || {
                assert!(call(backend, &pad, 8, 8, &filter, black_box(&mut out), 8));
            },
        );
    }
    let mut uv = [0; CDEF_PAIR_OUTPUT];
    let filter_pair = |uv: &mut [u16; CDEF_PAIR_OUTPUT]| {
        assert!(cdef_filter_block_chroma_pair_with(
            backend, &pad, 4, &filter, uv
        ));
    };
    filter_pair(&mut uv);
    let mut filter_output = uv;
    measure(&label("cdef_chroma_pair/4x4"), || {
        filter_pair(black_box(&mut filter_output));
    });
    let (u, v) = out.split_at_mut(128);
    measure(&label("cdef_publish_pair/4x4"), || {
        assert!(cdef_publish_chroma_pair_with(
            backend,
            black_box(&uv),
            [(black_box(&mut *u), 4), (black_box(&mut *v), 4)]
        ));
    });
    let mut y_segment = CdefLumaSegment::default();
    let mut uv_segment = CdefPairSegment::default();
    assert!(y_segment.gather_with(backend, &input, 44, 64, (4, 3)));
    assert!(uv_segment.gather_with(backend, &input, &input[32..], 22, 64, (3, 3)));
    measure(&label("cdef_gather/32x8"), || {
        assert!(black_box(&mut y_segment).gather_with(backend, &input, 44, 64, (4, 3)));
    });
    if let Some(bytes) = T::u8_slice(&input) {
        measure(&label("cdef_gather_bytes/32x8"), || {
            assert!(black_box(&mut y_segment).gather_bytes_with(backend, bytes, 44, 64, (4, 3)));
        });
        assert!(y_segment.gather_with(backend, &input, 44, 64, (4, 3)));
    }
    measure(&label("cdef_gather_pair/16x4"), || {
        assert!(black_box(&mut uv_segment).gather_with(
            backend,
            &input,
            &input[32..],
            22,
            64,
            (3, 3)
        ));
    });
    let unit = CdefUnitFilters::new(&CdefStrengths {
        y_pri: 6,
        y_sec: 2,
        uv_pri: 3,
        uv_sec: 1,
        damping: 4,
        coeff_shift: shift,
        uv_dir: CDEF_UV_DIR[1][1],
    });
    let run_segment = |luma: &CdefLumaSegment, pair: &CdefPairSegment, out: &mut [T]| {
        let (y, uv_out) = out.split_at_mut(40 * 8);
        let (u, v) = uv_out.split_at_mut(20 * 4);
        assert!(cdef_filter_segment_with(
            backend,
            luma,
            &unit,
            [CdefSegmentBlock {
                luma: true,
                chroma: true
            }; CDEF_SEGMENT_BLOCKS],
            [true; 3],
            ((y, 40), Some((pair, [(u, 20), (v, 20)]))),
        ));
    };
    measure(&label("cdef_segment/32x8"), || {
        run_segment(black_box(&y_segment), &uv_segment, black_box(&mut out));
    });
    if let Some(bytes) = T::u8_slice(&input) {
        assert!(unit.luma_bytes_suffice() && unit.chroma_bytes_suffice());
        let mut reference = vec![T::default(); 480];
        run_segment(&y_segment, &uv_segment, &mut reference);
        assert!(y_segment.gather_bytes_with(backend, bytes, 44, 64, (4, 3)));
        assert!(uv_segment.gather_bytes_with(backend, bytes, &bytes[32..], 22, 64, (3, 3)));
        assert!(y_segment.block(0).is_none());
        let mut packed = vec![T::default(); 480];
        run_segment(&y_segment, &uv_segment, &mut packed);
        assert!(
            reference
                .iter()
                .zip(&packed)
                .all(|(&a, &b)| a.to_u16() == b.to_u16())
        );
        measure(&label("cdef_segment_bytes/32x8"), || {
            run_segment(black_box(&y_segment), &uv_segment, black_box(&mut packed));
        });
    } else {
        for spread in [127u16, 255] {
            let samples: Vec<_> = input
                .iter()
                .enumerate()
                .map(|(i, &s)| {
                    let value = match i % 4 {
                        0 => 0,
                        1 => spread,
                        _ => s.to_u16() & spread,
                    };
                    T::try_from_u16(400 + value).unwrap()
                })
                .collect();
            assert!(y_segment.gather_with(backend, &samples, 44, 64, (4, 3)));
            assert!(uv_segment.gather_with(backend, &samples, &samples[32..], 22, 64, (3, 3)));
            for block in 0..CDEF_SEGMENT_BLOCKS {
                assert_eq!(y_segment.range(block), Some([400, 400 + spread]));
                assert_eq!(uv_segment.range(block), Some(spread));
            }
            measure(
                &format!("recon/cdef_segment_rebased/10bit/spread{spread}/32x8"),
                || {
                    run_segment(black_box(&y_segment), &uv_segment, black_box(&mut out));
                },
            );
        }
    }
    let edges = [DeblockEdge::new(192, 24, 8, 8, false, false).unwrap(); 8];
    let varied = [
        (1, 1),
        (2, 3),
        (3, 3),
        (1, 3),
        (3, 4),
        (4, 6),
        (6, 8),
        (8, 8),
    ]
    .map(|(neg, pos)| DeblockEdge::new(192, 24, neg, pos, false, false).unwrap());
    let lossless: [DeblockEdge; 8] =
        std::array::from_fn(|i| DeblockEdge::new(192, 24, 8, 8, i % 2 == 0, i % 2 == 1).unwrap());
    let block: Vec<_> = (0..32 * 32)
        .map(|i| {
            let x = i % 32;
            let y = i / 32;
            let value = 64 + x / 8 + y / 8 + 4 * (x >= 8) as u16 + 4 * (y >= 8) as u16;
            T::try_from_u16(value << shift).unwrap()
        })
        .collect();
    let mut buffer = block.clone();
    for vertical in [false, true] {
        let call = if vertical {
            deblock_vertical_edges_with
        } else {
            deblock_horizontal_edges_with
        };
        let first = if vertical { 8 } else { 8 * 32 };
        measure(
            &label(if vertical {
                "deblock_vertical_restore/32"
            } else {
                "deblock_horizontal_restore/32"
            }),
            || {
                buffer.copy_from_slice(black_box(&block));
                call(backend, black_box(&mut buffer), 32, first, &edges, depth).unwrap();
            },
        );
        let orientation = if vertical { "vertical" } else { "horizontal" };
        let empty = [DeblockEdge::NONE; 8];
        buffer.copy_from_slice(&block);
        call(backend, &mut buffer, 32, first, &empty, depth).unwrap();
        assert!(
            buffer
                .iter()
                .zip(&block)
                .all(|(&x, &y)| x.to_u16() == y.to_u16())
        );
        measure(
            &label(&format!("deblock_{orientation}_disabled/32")),
            || {
                call(
                    backend,
                    black_box(&mut buffer),
                    32,
                    first,
                    black_box(&empty),
                    depth,
                )
                .unwrap();
            },
        );
        for (kind, run) in [("mixed", &varied), ("lossless", &lossless)] {
            let mut reference = block.clone();
            for (i, edge) in run.iter().enumerate() {
                let position = first + i * 4 * if vertical { 32 } else { 1 };
                call(
                    backend,
                    &mut reference,
                    32,
                    position,
                    core::slice::from_ref(edge),
                    depth,
                )
                .unwrap();
            }
            buffer.copy_from_slice(&block);
            call(backend, &mut buffer, 32, first, run, depth).unwrap();
            assert!(
                buffer
                    .iter()
                    .zip(&reference)
                    .all(|(&x, &y)| x.to_u16() == y.to_u16())
            );
            assert!(
                buffer
                    .iter()
                    .zip(&block)
                    .any(|(&x, &y)| x.to_u16() != y.to_u16())
            );
            for (i, (&x, &y)) in buffer.iter().zip(&block).enumerate() {
                let (across, along) = if vertical {
                    (i % 32, i / 32)
                } else {
                    (i / 32, i % 32)
                };
                let edge = run[along / 4];
                if (across < 8 && edge.prev_lossless()) || (across >= 8 && edge.curr_lossless()) {
                    assert_eq!(x.to_u16(), y.to_u16());
                }
            }
            measure(
                &label(&format!("deblock_{orientation}_{kind}_restore/32")),
                || {
                    buffer.copy_from_slice(black_box(&block));
                    call(
                        backend,
                        black_box(&mut buffer),
                        32,
                        first,
                        black_box(run),
                        depth,
                    )
                    .unwrap();
                },
            );
        }
    }
}

fn wiener_classify<T: ReconSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    rows: &[&[T]],
    w: usize,
) {
    let backend = host.backend();
    let (first, origin) = if w == 64 { (0, -8) } else { (8, 0) };
    let classify = PcWienerClassifyParams {
        x: first,
        y: first,
        bit_depth: depth,
        base_q_idx: 110,
        block_start_x: 0,
        block_end_x: 63,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 63,
        tile_start_y: 0,
        tile_end_y: 63,
    };
    let source = (
        CheckedRows::new_with(backend, rows, depth).unwrap(),
        0,
        origin,
        origin,
    );
    let mut scratch = PcWienerClassifyScratch::default();
    let mut subclass_output = Vec::new();
    let table = pc_wiener_subclass_table(PC_WIENER_FULL_CLASSES, 0).unwrap();
    let skips: [u8; 32] = std::array::from_fn(|i| (i % 2) as u8);
    measure_warm_scratch(
        &format!("recon/pc_wiener_classify/{}bit/{w}x{w}", depth.bits()),
        || {
            black_box(
                pc_wiener_classify_grid_padded_classes_into_with(
                    backend,
                    &classify,
                    w / 4,
                    w / 4,
                    source,
                    |run| Ok(&skips[run.col..run.col + run.len]),
                    table,
                    &mut scratch,
                    &mut subclass_output,
                )
                .unwrap(),
            );
        },
    );
}

fn wiener<T: ReconSample>(host: ResolvedBackend, depth: BitDepth, w: usize) {
    let backend = host.backend();
    let input = samples::<T>(96 * 96, depth);
    let mut out = vec![T::default(); w * w];
    let rows = input.chunks_exact(96).collect::<Vec<_>>();
    let checked = CheckedRows::new_with(backend, &rows, depth).unwrap();
    let label = |name| format!("recon/{name}/{}bit/{w}x{w}", depth.bits());
    let cell_count = w * w / 16;
    let classes: Vec<_> = (0..cell_count).map(|i| (i % 8) as u8).collect();
    let pc = PcWienerFilter {
        width: w,
        height: w,
        output_stride: w,
        bit_depth: depth,
        filter_set_index: 0,
        subclasses: &classes,
    };
    let source = (checked, 0);
    measure(&label("pc_wiener_filter"), || {
        pc_wiener_filter_block_padded_with(backend, black_box(&mut out), &pc, source).unwrap();
    });
    if w == 32 {
        let mut out = vec![T::default(); 64 * 64];
        for (name, first) in [("fitting", 1), ("one-wide-cell", 0)] {
            let classes: Vec<_> = (0..16 * 16)
                .map(|i| {
                    if i % 16 == 0 {
                        first
                    } else {
                        1 + (i % 7) as u8
                    }
                })
                .collect();
            let pc = PcWienerFilter {
                width: 64,
                height: 64,
                output_stride: 64,
                subclasses: &classes,
                ..pc
            };
            let label = format!("recon/pc_wiener_filter/{}bit/64x64/{name}", depth.bits());
            measure(&label, || {
                pc_wiener_filter_block_padded_with(backend, black_box(&mut out), &pc, source)
                    .unwrap();
            });
        }
    }
    wiener_classify(host, depth, &rows, w);
    if w == 32 {
        wiener_classify(host, depth, &rows, 64);
    }
    let coeffs = [[1; WIENER_NS_LUMA_COEFFS], [-2; WIENER_NS_LUMA_COEFFS]];
    let luma = WienerNsLumaFilter {
        width: w,
        height: w,
        output_stride: w,
        bit_depth: depth,
        coeffs_by_class: &coeffs,
        subclasses: None,
    };
    let mut scratch = WienerNsLumaScratch::default();
    measure_warm_scratch(&label("wiener_ns_luma"), || {
        wiener_ns_filter_luma_block_padded_into_with(
            backend,
            black_box(&mut out),
            &luma,
            source,
            &mut scratch,
        )
        .unwrap();
    });
    let cells: Vec<_> = (0..cell_count).map(|i| (i % 2) as u8).collect();
    measure_warm_scratch(&label("wiener_ns_luma_cells"), || {
        wiener_ns_filter_luma_block_padded_cells_into_with(
            backend,
            black_box(&mut out),
            &luma,
            source,
            &cells,
            &mut scratch,
        )
        .unwrap();
    });
    let coeffs = [1; WIENER_NS_CHROMA_COEFFS];
    let chroma = WienerNsChromaFilter {
        x: 4,
        y: 4,
        width: w,
        height: w,
        output_stride: w,
        bit_depth: depth,
        coeffs: &coeffs,
        subsampling_x: 1,
        subsampling_y: 1,
        luma_start_x: 0,
        luma_end_x: 95,
        mi_rows: 24,
        cfl_ds_filter_index: 0,
    };
    let mut scratch = WienerNsChromaScratch::default();
    measure_warm_scratch(&label("wiener_ns_chroma"), || {
        wiener_ns_filter_chroma_block_padded_into_with(
            backend,
            black_box(&mut out),
            &chroma,
            (rows.as_slice(), 0),
            Some((rows.as_slice(), 0)),
            &mut scratch,
        )
        .unwrap();
    });
    for (name, sub, origin) in [
        ("wiener_ns_chroma_422", (1, 0), 4),
        ("wiener_ns_chroma_444", (0, 0), 4),
        ("wiener_ns_chroma_422_edge", (1, 0), 0),
        ("wiener_ns_chroma_444_edge", (0, 0), 0),
    ] {
        let filter = WienerNsChromaFilter {
            x: origin,
            y: origin,
            subsampling_x: sub.0,
            subsampling_y: sub.1,
            ..chroma
        };
        measure_warm_scratch(&label(name), || {
            wiener_ns_filter_chroma_block_padded_into_with(
                backend,
                black_box(&mut out),
                &filter,
                (rows.as_slice(), 0),
                Some((rows.as_slice(), 0)),
                &mut scratch,
            )
            .unwrap();
        });
    }
    if w == 16 {
        wiener_ns_filter_chroma_block_padded_into_with(
            backend,
            &mut out,
            &chroma,
            (rows.as_slice(), 0),
            Some((rows.as_slice(), 0)),
            &mut scratch,
        )
        .unwrap();
        for width in [4, 7, 8, 13] {
            let height = 7;
            let narrow = WienerNsChromaFilter {
                width,
                height,
                output_stride: width + 3,
                ..chroma
            };
            let guard = depth.max_sample();
            let mut output = vec![T::try_from_u16(guard).unwrap(); height * narrow.output_stride];
            let mut run = |output: &mut [T]| {
                wiener_ns_filter_chroma_block_padded_into_with(
                    backend,
                    output,
                    &narrow,
                    (rows.as_slice(), 0),
                    Some((rows.as_slice(), 0)),
                    &mut scratch,
                )
                .unwrap();
            };
            run(&mut output);
            for (row, group) in output.chunks_exact(narrow.output_stride).enumerate() {
                for (col, &got) in group[..width].iter().enumerate() {
                    assert_eq!(got.to_u16(), out[row * w + col].to_u16());
                }
                assert!(group[width..].iter().all(|sample| sample.to_u16() == guard));
            }
            measure(
                &format!(
                    "recon/wiener_ns_chroma_narrow/{}bit/{width}x{height}",
                    depth.bits()
                ),
                || {
                    run(black_box(&mut output));
                },
            );
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn reconstruction_filters() {
    let host = common::selected_backend();
    for count in [4, 8, 17] {
        let residual: Vec<i32> = (0..count).map(|i| [-3000, 0, 3000][i % 3]).collect();
        residual_case(
            host,
            BitDepth::Eight,
            &format!("recon/add_residual/8bit/tail{count}"),
            &samples::<u8>(count, BitDepth::Eight),
            &residual,
        );
        residual_case(
            host,
            BitDepth::Ten,
            &format!("recon/add_residual/10bit/tail{count}"),
            &samples::<u16>(count, BitDepth::Ten),
            &residual,
        );
    }
    atlas::<u8>(host, BitDepth::Eight);
    atlas::<u16>(host, BitDepth::Ten);
    atlas_enlargement::<u8>(host, BitDepth::Eight);
    atlas_enlargement::<u16>(host, BitDepth::Ten);
    atlas_shrink::run::<u8>(host, BitDepth::Eight);
    atlas_shrink::run::<u16>(host, BitDepth::Ten);
    for log in [3, 4] {
        intra::<u8>(host, BitDepth::Eight, log);
        intra::<u16>(host, BitDepth::Ten, log);
    }
    filtering::<u8>(host, BitDepth::Eight);
    filtering::<u16>(host, BitDepth::Ten);
    for width in [16, 32] {
        wiener::<u8>(host, BitDepth::Eight, width);
        wiener::<u16>(host, BitDepth::Ten, width);
    }
    workspace::run::<u8>(host, BitDepth::Eight);
    workspace::run::<u16>(host, BitDepth::Ten);
    workspace::clipped::<u8>(host, BitDepth::Eight);
    workspace::clipped::<u16>(host, BitDepth::Ten);
}
