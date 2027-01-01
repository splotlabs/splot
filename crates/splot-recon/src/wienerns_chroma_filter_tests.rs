// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.3 chroma non-separable Wiener filtering.

use super::*;
use crate::math::round2_i32;
use crate::restoration_test_pattern::pattern_plane;

fn padded_sample<T: ReconSample>(buf: &[&[T]], x: isize, y: isize) -> u16 {
    let row = y.clamp(0, buf.len() as isize - 1) as usize;
    buf[row][x.clamp(0, buf[row].len() as isize - 1) as usize].to_u16()
}

fn scalar_luma_sample<T: ReconSample>(
    ctx: &ChromaFilterContext,
    luma: &[&[T]],
    (ox, oy): (isize, isize),
    x: isize,
    y: isize,
) -> u16 {
    let lx = (x << ctx.subsampling_x).clamp(ctx.luma_start_x, ctx.luma_last_x);
    let ly = (y << ctx.subsampling_y).clamp(0, ctx.luma_last_y);
    let at = |dx: isize, dy: isize| {
        padded_sample(
            luma,
            lx + dx - (ox << ctx.subsampling_x),
            ly + dy - (oy << ctx.subsampling_y),
        )
    };
    if ctx.subsampling_x == 1 && ctx.subsampling_y == 1 && ctx.cfl_ds_filter_index <= 1 {
        let weights = if ctx.cfl_ds_filter_index == 0 {
            [[1, 1], [1, 1]]
        } else {
            [[2, 0], [2, 0]]
        };
        let sum = weights[0][0] * at(0, 0)
            + weights[0][1] * at(1, 0)
            + weights[1][0] * at(0, 1)
            + weights[1][1] * at(1, 1);
        sum >> 2
    } else {
        at(0, 0)
    }
}

fn reference_chroma<T: ReconSample>(
    out: &mut [T],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma: &[&[T]],
) {
    let r = WIENER_NS_CHROMA_TAP_RADIUS as isize;
    let origin = (params.x as isize - r, params.y as isize - r);
    let ctx = luma_context(&params.window).unwrap();
    let max_sample = i32::from(params.bit_depth.max_sample());
    for row in 0..params.height {
        for col in 0..params.width {
            let (x, y) = ((params.x + col) as isize, (params.y + row) as isize);
            let center = i32::from(padded_sample(chroma, x - origin.0, y - origin.1));
            let mut sum = center << WIENER_NS_PREC_BITS;
            for &(dy, dx, coeff_idx) in &WIENER_NS_CONFIG_UV {
                let tap = i32::from(padded_sample(chroma, x + dx - origin.0, y + dy - origin.1));
                sum += (tap - center) * i32::from(params.coeffs[coeff_idx]);
            }
            if params.reads_luma() {
                let luma_center = i32::from(scalar_luma_sample(&ctx, luma, origin, x, y));
                for (tap_idx, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
                    let coeff = params.coeffs[tap_idx + WIENER_NS_CHROMA_COEFF_SLOTS];
                    if coeff != 0 {
                        let tap = i32::from(scalar_luma_sample(&ctx, luma, origin, x + dx, y + dy));
                        sum += (tap - luma_center) * i32::from(coeff);
                    }
                }
            }
            let val = round2_i32(sum, WIENER_NS_PREC_BITS).clamp(0, max_sample) as u16;
            out[row * params.output_stride + col] = T::try_from_u16(val).unwrap();
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_wiener_chroma() {
    time_chroma::<u8>(BitDepth::Eight);
    time_chroma::<u16>(BitDepth::Ten);
}

fn time_chroma<T: LumaSimdSource + ChromaOutputSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let (policy, backend) = crate::kernel_backend::policy_and_backend();
    let filter = [
        ("", 1, 1, 4, true),
        ("_422", 1, 0, 4, true),
        ("_444", 0, 0, 4, true),
        ("_422_edge", 1, 0, 0, true),
        ("_444_edge", 0, 0, 0, true),
        ("_no_luma", 1, 1, 4, false),
    ];
    let cases = [16, 32]
        .into_iter()
        .flat_map(|w| {
            filter.map(|(name, sx, sy, origin, reads_luma)| {
                (w, w, name, sx, sy, origin, 0, reads_luma, "filter")
            })
        })
        .chain([4, 7, 8, 13].map(|w| (w, 7, "_narrow", 1, 1, 4, 0, true, "filter")))
        .chain((0..4).flat_map(|ds| {
            [
                (
                    3,
                    5,
                    "_downsample",
                    u8::from(ds != 3),
                    u8::from(ds < 2),
                    4,
                    ds,
                    true,
                    "downsample",
                ),
                (
                    8,
                    7,
                    "_downsample",
                    u8::from(ds != 3),
                    u8::from(ds < 2),
                    4,
                    ds,
                    true,
                    "downsample",
                ),
                (32, 32, "_downsample", 1, 1, 0, ds, true, "downsample"),
                (32, 32, "_reuse_luma", 1, 1, 0, ds, true, "reuse"),
            ]
        }))
        .chain(
            [(8, 4), (8, 7), (9, 2), (13, 7), (16, 16), (17, 9), (32, 32)]
                .map(|(w, h)| (w, h, "_bound", 1, 1, 4, 0, true, "bound")),
        );
    for (w, h, name, sx, sy, origin, ds, reads_luma, work) in cases {
        let suffix = if work == "filter" {
            String::new()
        } else {
            format!("/filter{ds}")
        };
        let label = format!(
            "recon/wiener_ns_chroma{name}/{}bit/{w}x{h}{suffix}",
            depth.bits()
        );
        let selected = if work == "bound" {
            ["generic", "native", "wide"]
                .iter()
                .any(|route| selected_case(&format!("{label}/{route}")))
        } else {
            selected_case(&label)
        };
        if !selected {
            continue;
        }
        let (cw, ch, stride) = (w + 2 * R, h + 2 * R, w + 3);
        let (lw, lh) = (cw << sx, ch << sy);
        let chroma = pattern_plane::<T>(cw, ch, depth, 3, 0x2545_f491_4f6c_dd1d);
        let luma = pattern_plane::<T>(lw, lh, depth, 3, 0x9e37_79b9_7f4a_7c15);
        let (crows, lrows): (Vec<_>, Vec<_>) = (
            chroma.chunks_exact(cw).collect(),
            luma.chunks_exact(lw).collect(),
        );
        let mut coeffs = [1i16; WIENER_NS_CHROMA_COEFFS];
        if !reads_luma {
            coeffs[WIENER_NS_CHROMA_COEFF_SLOTS..].fill(0);
        }
        let window = WienerNsChromaLumaWindow {
            x: origin,
            y: origin,
            width: w,
            height: h,
            bit_depth: depth,
            subsampling_x: sx,
            subsampling_y: sy,
            luma_start_x: 0,
            luma_end_x: (origin + w + 8) << sx,
            mi_rows: ((origin + h + 8) << sy).div_ceil(4),
            cfl_ds_filter_index: ds,
        };
        let params = WienerNsChromaFilter {
            window,
            output_stride: stride,
            coeffs: &coeffs,
        };
        let work_samples = if work == "downsample" { cw * ch } else { w * h };
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{},"width":{w},"height":{h},"output_stride":{stride},"chroma_source_stride":{cw},"luma_source_stride":{lw},"origin":[{origin},{origin}],"subsampling":[{sx},{sy}],"luma_end_x":{},"mi_rows":{},"downsample_filter":{ds},"reads_luma":{reads_luma},"guard":7,"pixels_per_call":{work_samples},"timed_work":"{work}"}}"#,
            depth.bits(),
            size_of::<T>() * 8,
            params.luma_end_x,
            params.mi_rows,
        );
        let hash = fingerprint(
            chroma
                .iter()
                .chain(&luma)
                .flat_map(|&s| s.to_u16().to_le_bytes())
                .chain(coeffs.iter().flat_map(|&c| c.to_le_bytes())),
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: hash,
            requested_policy: policy.as_str(),
            resolved_backend: backend.name(),
            implementation: &format!("wiener.ns.chroma.{work}"),
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let origin_i = origin as isize - R as isize;
        let mut scratch = WienerNsChromaScratch::default();
        if work != "filter" {
            wiener_ns_chroma_luma_window_with(backend, &window, &lrows, &mut scratch).unwrap();
        }
        if work == "downsample" {
            scratch.luma_ds.fill(depth.max_sample() + 1);
            checked_case(
                &label,
                &fixture,
                &mut scratch,
                |scratch| {
                    wiener_ns_chroma_luma_window_with(backend, &window, &lrows, scratch).unwrap();
                },
                |scratch, ()| {
                    let ctx = luma_context(&window).unwrap();
                    assert_eq!(scratch.luma_ds.len(), cw * ch);
                    for (idx, &got) in scratch.luma_ds.iter().enumerate() {
                        assert_eq!(
                            got,
                            scalar_luma_sample(
                                &ctx,
                                &lrows,
                                (origin_i, origin_i),
                                origin_i + (idx % cw) as isize,
                                origin_i + (idx / cw) as isize
                            )
                        );
                    }
                },
            );
            continue;
        }
        let guard = T::try_from_u16(7).unwrap();
        let check = |out: &[T]| {
            let mut expected = vec![guard; stride * h];
            reference_chroma(&mut expected, &params, &crows, &lrows);
            assert_eq!(out, &expected);
        };
        if work == "bound" {
            let luma_rows: Vec<_> = scratch.luma_ds.chunks_exact(cw).collect();
            let max = depth.max_sample();
            macro_rules! register {
                ($name:literal, $isa:expr, $source:expr, $run:expr) => {
                    checked_case(
                        &format!("{label}/{}", $name),
                        &Fixture {
                            implementation: &format!("wiener.ns.chroma.{}.{}", $name, $isa),
                            source: $source,
                            production_dispatch: false,
                            ..fixture
                        },
                        vec![guard; stride * h].as_mut_slice(),
                        $run,
                        |out, wrote| {
                            assert!(wrote);
                            check(out);
                        },
                    )
                };
            }
            let isa = backend.without_avx512().name();
            splot_core::with_simd!(backend, simd => register!("generic", isa, KernelSource::generic(isa), |out| {
                filter_chroma_lanes8(simd, out, &params, &crows, &luma_rows, max);
                true
            }));
            #[cfg(target_arch = "x86_64")]
            if (w >= 16 && h >= 2 || avx512::fits_narrow(w, h))
                && let Some(t) = backend.avx512_token()
            {
                register!("wide", "avx512", KernelSource::generic("avx512"), |out| {
                    t.vectorize(
                        #[inline(always)]
                        || {
                            if w >= 16 {
                                avx512::wide(t, out, &params, &crows, &luma_rows, max)
                            } else {
                                avx512::narrow(t, out, &params, &crows, &luma_rows, max)
                            }
                        },
                    )
                });
            }
            #[cfg(target_arch = "aarch64")]
            if w >= 16
                && let Some(token) = backend.neon_token()
            {
                register!("native", "neon", KernelSource::NativeSimd("neon"), |out| {
                    filter_chroma_block_neon(token, out, &params, &crows, &luma_rows, max)
                });
            }
            #[cfg(target_arch = "x86_64")]
            if let Some(token) = backend.avx2_token() {
                register!("native", "avx2", KernelSource::NativeSimd("avx2"), |out| {
                    if w >= 16 {
                        filter_chroma_avx2::<_, _, false>(
                            token, out, &params, &crows, &luma_rows, max,
                        )
                    } else {
                        filter_chroma_avx2::<_, _, true>(
                            token, out, &params, &crows, &luma_rows, max,
                        )
                    }
                });
            }
            continue;
        }
        let mut state = (vec![guard; stride * h], scratch);
        let run = |(out, scratch): &mut (Vec<T>, WienerNsChromaScratch)| {
            if work == "filter" && reads_luma {
                wiener_ns_chroma_luma_window_with(backend, &window, &lrows, scratch).unwrap();
            }
            wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                backend,
                out,
                &params,
                (&crows, 0),
                scratch,
            )
            .unwrap();
        };
        run(&mut state);
        state.0.fill(guard);
        checked_case(&label, &fixture, &mut state, run, |(out, _), ()| check(out));
    }
}

fn check_chroma<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let coeffs_with_luma = [
        3, -2, 5, -1, 4, -3, 2, -2, 3, -1, 1, -1, 2, -2, 1, -1, 2, -1,
    ];
    let extremes = [i16::MAX; WIENER_NS_CHROMA_COEFFS];
    let four_luma_taps = [
        2740, 2740, 2740, 2740, 2740, 2740, 8192, 8192, 8192, 8192, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let coeffs_chroma_only = [3, -2, 5, -1, 4, -3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut scratch = WienerNsChromaScratch::default();
    for (sub_x, sub_y) in [(1u8, 1u8), (1, 0), (0, 0)] {
        for ds_idx in 0..=3u8 {
            for (width, height) in [
                (1, 1),
                (2, 3),
                (3, 5),
                (4, 4),
                (4, 65),
                (5, 7),
                (7, 5),
                (8, 1),
                (8, 3),
                (8, 4),
                (8, 7),
                (8, 65),
                (9, 2),
                (9, 65),
                (11, 4),
                (12, 4),
                (13, 3),
                (15, 5),
                (16, 3),
                (17, 9),
                (28, 2),
                (29, 3),
                (31, 4),
                (32, 8),
                (33, 3),
                (48, 7),
                (49, 5),
                (59, 5),
                (60, 3),
                (61, 4),
                (65, 2),
            ] {
                let (cpw, cph, stride) = (width + 2 * R, height + 2 * R, width + 3);
                let (lpw, lph) = (cpw << sub_x, cph << sub_y);
                for kind in 0..4u8 {
                    let col = usize::from(kind & 1);
                    let pitch = cpw + usize::from(kind);
                    let chroma_seed = 0x2545_f491_4f6c_dd1c ^ ((cpw as u64) << 12);
                    let luma_seed = 0x2545_f491_4f6c_dd1f ^ ((lpw as u64) << 12);
                    let cbuf = pattern_plane::<T>(pitch, cph, depth, kind, chroma_seed);
                    let lbuf = pattern_plane::<T>(lpw, lph, depth, kind, luma_seed);
                    let crows: Vec<_> = cbuf.chunks_exact(pitch).collect();
                    let lrows: Vec<_> = lbuf.chunks_exact(lpw).collect();
                    let trimmed: Vec<_> = crows.iter().map(|row| &row[col..][..cpw]).collect();
                    let clip = matches!(width, 12 | 15 | 32 | 59);
                    let window = WienerNsChromaLumaWindow {
                        x: 4,
                        y: 4,
                        width,
                        height,
                        bit_depth: depth,
                        subsampling_x: sub_x,
                        subsampling_y: sub_y,
                        luma_start_x: if clip { 5 + width % 2 } else { 0 },
                        luma_end_x: (4 + width + if clip { 0 } else { 8 }) << sub_x,
                        mi_rows: ((4 + height + 8) << sub_y).div_ceil(4),
                        cfl_ds_filter_index: ds_idx,
                    };
                    for backend in crate::wide_kernels::test_support::host_backends() {
                        wiener_ns_chroma_luma_window_with(backend, &window, &lrows, &mut scratch)
                            .unwrap();
                        for coeffs in [
                            &coeffs_with_luma,
                            &coeffs_chroma_only,
                            &four_luma_taps,
                            &extremes,
                        ] {
                            let params = WienerNsChromaFilter {
                                window,
                                output_stride: stride,
                                coeffs,
                            };
                            let [mut ref_out, mut got_out] =
                                core::array::from_fn(|_| vec![T::default(); height * stride]);
                            reference_chroma(&mut ref_out, &params, &trimmed, &lrows);
                            wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                                backend,
                                &mut got_out,
                                &params,
                                (&crows, col),
                                &scratch,
                            )
                            .unwrap();
                            assert_eq!(
                                got_out, ref_out,
                                "chroma {width}x{height} {depth:?} sub=({sub_x},{sub_y}) ds={ds_idx} kind={kind}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn wiener_ns_chroma_matches_scalar_oracle_across_depths_subsampling_and_patterns() {
    check_chroma::<u8>(BitDepth::Eight);
    check_chroma::<u16>(BitDepth::Eight);
    check_chroma::<u16>(BitDepth::Ten);
}

#[test]
fn wiener_ns_chroma_rejects_invalid_inputs() {
    let backend = crate::test_backend();
    let mut scratch = WienerNsChromaScratch::default();
    let coeffs = [1i16; WIENER_NS_CHROMA_COEFFS];
    let (bad_row, good_row) = (vec![1024u16; 32], vec![255u16; 32]);
    let (bad_rows, good_rows) = (vec![bad_row.as_slice(); 32], vec![good_row.as_slice(); 32]);
    let window = WienerNsChromaLumaWindow {
        x: 4,
        y: 4,
        width: 4,
        height: 4,
        bit_depth: BitDepth::Ten,
        subsampling_x: 1,
        subsampling_y: 1,
        luma_start_x: 0,
        luma_end_x: 63,
        mi_rows: 16,
        cfl_ds_filter_index: 0,
    };
    let params = WienerNsChromaFilter {
        window,
        output_stride: 4,
        coeffs: &coeffs,
    };
    let mut out = vec![0u16; 16];
    assert!(matches!(
        wiener_ns_chroma_luma_window_with(backend, &window, &bad_rows, &mut scratch),
        Err(ReconError::SampleOutOfRange { .. })
    ));
    assert!(matches!(
        wiener_ns_chroma_luma_window_with(
            backend,
            &WienerNsChromaLumaWindow {
                cfl_ds_filter_index: 4,
                ..window
            },
            &good_rows,
            &mut scratch
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
            backend,
            &mut out,
            &params,
            (&good_rows[..2], 0),
            &scratch
        ),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    wiener_ns_chroma_luma_window_with(
        backend,
        &WienerNsChromaLumaWindow {
            bit_depth: BitDepth::Eight,
            ..window
        },
        &good_rows,
        &mut scratch,
    )
    .unwrap();
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
            backend,
            &mut out,
            &params,
            (&good_rows, 0),
            &scratch
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
}

#[test]
fn padded_chroma_range_respects_column_and_first_error() {
    let backend = crate::test_backend();
    for width in [
        3, 4, 5, 7, 8, 9, 12, 15, 16, 17, 23, 24, 31, 32, 33, 63, 64, 65, 72, 97,
    ] {
        let mut good = [u16::MAX; 104];
        good[3..3 + width].fill(1023);
        let mut bad = good;
        let check = |rows: &[&[u16]]| validate_padded_samples(backend, (rows, 3), (width, 3), 1023);
        check(&[good.as_slice(); 3]).unwrap();
        for x in 0..width {
            bad[3 + x] = 1024;
            assert!(matches!(
                check(&[&good, &bad, &bad]),
                Err(ReconError::SampleOutOfRange { plane: PlaneId::U, sample_index, value: 1024, .. })
                    if sample_index == width + x
            ));
            bad[3 + x] = 1023;
        }
        bad[3] = 1024;
        assert!(matches!(
            check(&[&good, &bad, &good[..2 + width]]),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }
}

#[test]
fn wiener_ns_chroma_luma_window_rejects_out_of_range_intervals() {
    let row: [u16; 32] = core::array::from_fn(|i| 27 * i as u16);
    let rows = [row.as_slice(); 32];
    let coeffs = [1i16; WIENER_NS_CHROMA_COEFFS];
    let far_end = isize::MAX as usize;
    let mut out = [0u16; 16];
    let cases = [
        (0, 1, far_end - 1, far_end),
        (2, 1, far_end - 1, far_end),
        (0, 0, far_end - 1, far_end),
        (4, 1, 0, 2),
        (0, 1, 12, 13),
    ];
    for backend in crate::wide_kernels::test_support::host_backends() {
        for (x, subsampling_x, luma_start_x, luma_end_x) in cases {
            let window = WienerNsChromaLumaWindow {
                x,
                y: 0,
                width: 4,
                height: 4,
                bit_depth: BitDepth::Ten,
                subsampling_x,
                subsampling_y: 1,
                luma_start_x,
                luma_end_x,
                mi_rows: 4,
                cfl_ds_filter_index: 0,
            };
            let mut scratch = WienerNsChromaScratch::default();
            assert!(
                wiener_ns_chroma_luma_window_with(backend, &window, &rows, &mut scratch).is_err()
            );
            assert!(scratch.luma_window.is_none());
            let params = WienerNsChromaFilter {
                window,
                output_stride: 4,
                coeffs: &coeffs,
            };
            assert!(
                wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                    backend,
                    &mut out,
                    &params,
                    (&rows, 0),
                    &scratch,
                )
                .is_err()
            );
        }
    }
}
