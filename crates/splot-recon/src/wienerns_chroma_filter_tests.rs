// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.3 chroma non-separable Wiener filtering.

use super::*;

use crate::restoration_test_pattern::pattern_plane;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_wiener_chroma() {
    time_chroma::<u8>(BitDepth::Eight);
    time_chroma::<u16>(BitDepth::Ten);
}

fn time_chroma<T: ReconSample + LumaSimdSource + ChromaOutputSample>(depth: BitDepth) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};

    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let cases = [16, 32]
        .into_iter()
        .flat_map(|w| {
            [
                ("wiener_ns_chroma", 1, 1, 4, 0, true, "filter"),
                ("wiener_ns_chroma_422", 1, 0, 4, 0, true, "filter"),
                ("wiener_ns_chroma_444", 0, 0, 4, 0, true, "filter"),
                ("wiener_ns_chroma_422_edge", 1, 0, 0, 0, true, "filter"),
                ("wiener_ns_chroma_444_edge", 0, 0, 0, 0, true, "filter"),
                ("wiener_ns_chroma_no_luma", 1, 1, 4, 0, false, "filter"),
            ]
            .map(|profile| (w, w, profile))
        })
        .chain([4, 7, 8, 13].map(|w| {
            (
                w,
                7,
                ("wiener_ns_chroma_narrow", 1, 1, 4, 0, true, "filter"),
            )
        }))
        .chain((0..4).flat_map(|ds| {
            [
                (
                    32,
                    32,
                    (
                        "wiener_ns_chroma_downsample",
                        1,
                        1,
                        0,
                        ds,
                        true,
                        "downsample",
                    ),
                ),
                (
                    32,
                    32,
                    ("wiener_ns_chroma_reuse_luma", 1, 1, 0, ds, true, "reuse"),
                ),
            ]
        }))
        .chain(
            [(13, 7), (32, 32)]
                .map(|(w, h)| (w, h, ("wiener_ns_chroma_bound", 1, 1, 4, 0, true, "bound"))),
        );
    for (w, h, (name, sx, sy, origin, ds, reads_luma, work)) in cases {
        let suffix = if work == "filter" {
            String::new()
        } else {
            format!("/filter{ds}")
        };
        let label = format!("recon/{name}/{}bit/{w}x{h}{suffix}", depth.bits());
        let bound_selected = work == "bound"
            && ["generic", "native"]
                .iter()
                .any(|name| selected_case(&format!("{label}/{name}")));
        if !(selected_case(&label) || bound_selected) {
            continue;
        }
        let cw = w + 2 * R;
        let ch = h + 2 * R;
        let lw = cw << sx;
        let lh = ch << sy;
        let stride = w + 3;
        let chroma = pattern_plane::<T>(cw, ch, depth, 3, 0x2545_f491_4f6c_dd1d);
        let luma = pattern_plane::<T>(lw, lh, depth, 3, 0x9e37_79b9_7f4a_7c15);
        let crows: Vec<_> = chroma.chunks_exact(cw).collect();
        let lrows: Vec<_> = luma.chunks_exact(lw).collect();
        let mut coeffs = [1i16; WIENER_NS_CHROMA_COEFFS];
        if !reads_luma {
            coeffs[WIENER_NS_CHROMA_COEFF_SLOTS..].fill(0);
        }
        let params = WienerNsChromaFilter {
            x: origin,
            y: origin,
            width: w,
            height: h,
            bit_depth: depth,
            output_stride: stride,
            coeffs: &coeffs,
            subsampling_x: sx,
            subsampling_y: sy,
            luma_start_x: 0,
            luma_end_x: (origin + w + 8) << sx,
            mi_rows: ((origin + h + 8) << sy).div_ceil(4),
            cfl_ds_filter_index: ds,
        };
        let window = params.luma_window();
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
            resolved_backend: resolved.name(),
            implementation: &format!("wiener.ns.chroma.{work}"),
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let origin = origin as isize - R as isize;
        let sample = |buf: &[&[T]], x: isize, y: isize| {
            let row = y.clamp(0, buf.len() as isize - 1) as usize;
            buf[row][x.clamp(0, buf[row].len() as isize - 1) as usize]
        };
        let src_luma = |x, y| sample(&lrows, x - (origin << sx), y - (origin << sy));
        let mut scratch = WienerNsChromaScratch::default();
        if work != "filter" {
            wiener_ns_chroma_luma_window_with(backend, &window, &lrows, &mut scratch).unwrap();
        }
        if work == "downsample" {
            checked_case(
                &label,
                &fixture,
                &mut scratch,
                |scratch| {
                    wiener_ns_chroma_luma_window_with(backend, &window, &lrows, scratch).unwrap();
                },
                |scratch, ()| {
                    let context = luma_context(&window).unwrap();
                    assert_eq!(scratch.luma_ds.len(), cw * ch);
                    let mut src_luma = src_luma;
                    for (i, &got) in scratch.luma_ds.iter().enumerate() {
                        assert_eq!(
                            got,
                            get_luma_sample(
                                &context,
                                origin + (i % cw) as isize,
                                origin + (i / cw) as isize,
                                depth.max_sample(),
                                &mut src_luma
                            )
                            .unwrap()
                        );
                    }
                },
            );
            continue;
        }
        let guard = T::try_from_u16(7).unwrap();
        let check = |out: &[T]| {
            let mut expected = vec![guard; stride * h];
            wiener_ns_filter_chroma_block(
                &mut expected,
                &params,
                |x, y| sample(&crows, x - origin, y - origin),
                src_luma,
            )
            .unwrap();
            assert!(
                out.iter()
                    .zip(&expected)
                    .all(|(&a, &b)| a.to_u16() == b.to_u16())
            );
        };
        if work == "bound" {
            let luma_rows: Vec<_> = scratch.luma_ds.chunks_exact(cw).collect();
            let max = depth.max_sample();
            macro_rules! register {
                ($name:literal,$isa:expr,$source:expr,$run:expr) => {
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
                    );
                };
            }
            let isa = backend.kind().as_str();
            splot_core::with_simd!(backend, simd => {
                register!("generic", isa, KernelSource::generic(isa), |out| {
                    filter_chroma_lanes8(simd, out, &params, &crows, &luma_rows, max);
                    true
                });
            });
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
                        filter_chroma_block_avx2(token, out, &params, &crows, &luma_rows, max)
                    } else {
                        filter_chroma_narrow_avx2(token, out, &params, &crows, &luma_rows, max)
                    }
                });
            }
            continue;
        }
        let mut state = (vec![guard; stride * h], scratch);
        let run = |(out, scratch): &mut (Vec<T>, WienerNsChromaScratch)| {
            if work == "reuse" {
                wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                    backend,
                    out,
                    &params,
                    (&crows, 0),
                    scratch,
                )
            } else {
                wiener_ns_filter_chroma_block_padded_into_with(
                    backend,
                    out,
                    &params,
                    (&crows, 0),
                    reads_luma.then_some((lrows.as_slice(), 0)),
                    scratch,
                )
            }
            .unwrap();
        };
        run(&mut state);
        state.0.fill(guard);
        checked_case(&label, &fixture, &mut state, run, |(out, _), ()| check(out));
    }
}

fn check_chroma<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let coeffs_with_luma: [i16; WIENER_NS_CHROMA_COEFFS] = [
        3, -2, 5, -1, 4, -3, 2, -2, 3, -1, 1, -1, 2, -2, 1, -1, 2, -1,
    ];
    let coeffs_chroma_only: [i16; WIENER_NS_CHROMA_COEFFS] =
        [3, -2, 5, -1, 4, -3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut scratch = WienerNsChromaScratch::default();

    for (sub_x, sub_y) in [(1u8, 1u8), (1, 0), (0, 0)] {
        for ds_idx in 0..=3u8 {
            for (w, h) in [(1, 1), (4, 4), (7, 5), (17, 9)] {
                let cpw = w + 2 * R;
                let cph = h + 2 * R;
                let lpw = cpw << sub_x;
                let lph = cph << sub_y;
                let stride = w + 3;
                let origin_x = 4usize;
                let origin_y = 4usize;
                for kind in 0..4u8 {
                    let seed = 0x2545_f491_4f6c_dd1d;
                    let cbuf =
                        pattern_plane::<T>(cpw, cph, depth, kind, seed ^ 1 ^ ((cpw as u64) << 12));
                    let lbuf =
                        pattern_plane::<T>(lpw, lph, depth, kind, seed ^ 2 ^ ((lpw as u64) << 12));
                    let crows: Vec<&[T]> = cbuf.chunks_exact(cpw).collect();
                    let lrows: Vec<&[T]> = lbuf.chunks_exact(lpw).collect();
                    let luma_origin_x = (origin_x as isize - R as isize) << sub_x;
                    let luma_origin_y = (origin_y as isize - R as isize) << sub_y;
                    for (coeffs, pass_luma) in
                        [(&coeffs_with_luma, true), (&coeffs_chroma_only, false)]
                    {
                        let params = WienerNsChromaFilter {
                            x: origin_x,
                            y: origin_y,
                            width: w,
                            height: h,
                            output_stride: stride,
                            bit_depth: depth,
                            coeffs,
                            subsampling_x: sub_x,
                            subsampling_y: sub_y,
                            luma_start_x: 0,
                            luma_end_x: (origin_x + w + 8) << sub_x,
                            mi_rows: ((origin_y + h + 8) << sub_y).div_ceil(4),
                            cfl_ds_filter_index: ds_idx,
                        };
                        let mut ref_out = vec![T::default(); h * stride];
                        let mut got_out = vec![T::default(); h * stride];
                        wiener_ns_filter_chroma_block(
                            &mut ref_out,
                            &params,
                            |x, y| {
                                let cx = (x - (origin_x as isize - R as isize))
                                    .clamp(0, cpw as isize - 1)
                                    as usize;
                                let cy = (y - (origin_y as isize - R as isize))
                                    .clamp(0, cph as isize - 1)
                                    as usize;
                                crows[cy][cx]
                            },
                            |x, y| {
                                let lx = (x - luma_origin_x).clamp(0, lpw as isize - 1) as usize;
                                let ly = (y - luma_origin_y).clamp(0, lph as isize - 1) as usize;
                                lrows[ly][lx]
                            },
                        )
                        .unwrap();
                        wiener_ns_filter_chroma_block_padded_into(
                            &mut got_out,
                            &params,
                            (&crows, 0),
                            pass_luma.then_some((&lrows, 0)),
                            &mut scratch,
                        )
                        .unwrap();
                        assert_eq!(
                            got_out, ref_out,
                            "chroma {w}x{h} {depth:?} sub=({sub_x},{sub_y}) ds={ds_idx} kind={kind}"
                        );
                        if pass_luma {
                            got_out.fill(T::default());
                            wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                                crate::test_backend(),
                                &mut got_out,
                                &params,
                                (&crows, 0),
                                &scratch,
                            )
                            .unwrap();
                            assert_eq!(got_out, ref_out, "prepared luma {w}x{h} {depth:?}");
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
    let mut scratch = WienerNsChromaScratch::default();
    let coeffs = [1i16; WIENER_NS_CHROMA_COEFFS];
    let row = vec![1024u16; 32];
    let rows = vec![row.as_slice(); 32];
    let params = WienerNsChromaFilter {
        x: 4,
        y: 4,
        width: 4,
        height: 4,
        output_stride: 4,
        bit_depth: BitDepth::Ten,
        coeffs: &coeffs,
        subsampling_x: 1,
        subsampling_y: 1,
        luma_start_x: 0,
        luma_end_x: 63,
        mi_rows: 16,
        cfl_ds_filter_index: 0,
    };
    let mut out = vec![0u16; 16];
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_into(
            &mut out,
            &params,
            (&rows, 0),
            Some((&rows, 0)),
            &mut scratch
        ),
        Err(ReconError::SampleOutOfRange { .. })
    ));
    let bad_ds = WienerNsChromaFilter {
        cfl_ds_filter_index: 4,
        ..params
    };
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_into(
            &mut out,
            &bad_ds,
            (&rows, 0),
            Some((&rows, 0)),
            &mut scratch
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_into(
            &mut out,
            &params,
            (&rows[..2], 0),
            None,
            &mut scratch
        ),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    let luma_eight = WienerNsChromaLumaWindow {
        bit_depth: BitDepth::Eight,
        ..params.luma_window()
    };
    let luma = vec![255u16; 32];
    let eight_bit_rows = vec![luma.as_slice(); 32];
    wiener_ns_chroma_luma_window_with(
        crate::test_backend(),
        &luma_eight,
        &eight_bit_rows,
        &mut scratch,
    )
    .unwrap();
    let chroma = vec![0u16; 32];
    let chroma_rows = vec![chroma.as_slice(); 32];
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
            crate::test_backend(),
            &mut out,
            &params,
            (&chroma_rows, 0),
            &scratch
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
}
