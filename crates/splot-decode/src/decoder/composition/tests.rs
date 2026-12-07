// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::headers::atlas_segment::AtlasMultistreamSegment;
use splot_core::simd::{SimdPolicy, resolve_backend};
use splot_recon::{AtlasSample, ReconSample};

fn view<T: ReconSample>(samples: &[T], w: usize, h: usize) -> PlaneRef<'_, T> {
    PlaneRef::new(samples, w, PlaneRect::new(0, 0, w, h).unwrap()).unwrap()
}

fn segment(id: u8, x: u32, y: u32, w: u32, h: u32) -> AtlasMultistreamSegment {
    AtlasMultistreamSegment {
        input_stream_id: id,
        top_left_pos_x: x,
        top_left_pos_y: y,
        width: w,
        height: h,
        alpha_segment_flag: false,
    }
}

fn check_placement(backend: SimdBackend) {
    let g = Geometry {
        size: [4, 2],
        chroma: [4, 2],
        depth: BitDepth::Eight,
        format: PixelFormat::Yuv444,
        samples: 24,
    };
    let mut work = Storage::default();
    let a = [10, 20, 30, 40];
    let b = [100, 110, 120, 130];
    for (id, delta) in [(PlaneId::Y, 0), (PlaneId::U, 3), (PlaneId::V, 7)] {
        let mut dest = [99u8; 8];
        for (s, data) in [(segment(9, 2, 0, 2, 2), b), (segment(4, 0, 0, 2, 2), a)] {
            let src = data.map(|n| n + delta);
            render::paint(
                backend,
                &mut dest,
                &mut [],
                &mut work,
                g,
                id,
                &s,
                view(&src, 2, 2),
                None,
            )
            .unwrap();
        }
        assert_eq!(
            dest,
            [10, 20, 100, 110, 30, 40, 120, 130].map(|n| n + delta)
        );
    }
    let mut dest = [99u8; 8];
    for (s, data) in [(segment(4, 1, 0, 2, 2), a), (segment(9, 2, 1, 4, 2), b)] {
        render::paint(
            backend,
            &mut dest,
            &mut [],
            &mut work,
            g,
            PlaneId::Y,
            &s,
            view(&data, 2, 2),
            None,
        )
        .unwrap();
    }
    assert_eq!(dest, [99, 10, 20, 99, 99, 30, 100, 100]);
}

#[test]
fn placement_preserves_planes_order_background_and_clips_after_scaling() {
    check_placement(resolve_backend(SimdPolicy::Auto).unwrap().backend());
}

fn check_alpha(backend: SimdBackend) {
    let g = Geometry {
        size: [8, 4],
        chroma: [4, 2],
        depth: BitDepth::Ten,
        format: PixelFormat::Yuv420,
        samples: 48,
    };
    let mut alpha = Storage::default();
    let mut temp = [0; 8];
    let mut dest = [20u16; 8];
    let weights = [0u8, 63, 128, 93, 255, 0, 0, 0, 0, 0];
    let mask = PictureSamples::Eight(view(&weights, 5, 2));
    let tex = [220u16; 8];
    render::paint(
        backend,
        &mut dest,
        &mut temp,
        &mut alpha,
        g,
        PlaneId::U,
        &segment(4, 0, 0, 8, 4),
        view(&tex, 4, 2),
        Some((&segment(9, 2, 0, 5, 2), mask)),
    )
    .unwrap();
    assert_eq!(dest, [220, 20, 120, 219, 220, 220, 220, 220]);
    let mut output = [0u16; 33];
    let source: Vec<_> = (0..701).map(|n| n as u16).collect();
    for width in [1, 7, 130, 389, 1024] {
        let len = (width as usize).min(output.len());
        u16::nearest_atlas_row(backend, &mut output[..len], &source, width, 0, false).unwrap();
        for (i, &sample) in output[..len].iter().enumerate() {
            assert_eq!(sample as usize, i * 701 / width as usize);
        }
    }
}

#[test]
fn chroma_uses_offset_alpha_and_full_opacity_outside_its_rectangle() {
    check_alpha(resolve_backend(SimdPolicy::Auto).unwrap().backend());
}

#[test]
fn limited_range_background_uses_bt709_coefficients() {
    assert_eq!(render::background(None, BitDepth::Eight), [16, 128, 128]);
    assert_eq!(render::background(None, BitDepth::Ten), [64, 512, 512]);
    assert_eq!(
        render::background(Some((235, 16, 16)), BitDepth::Eight),
        [63, 102, 240]
    );
}

#[test]
fn invalid_pairing_format_and_geometry_fail_before_allocation() {
    let limits = DecodeLimits::default();
    let texture = segment(3, 0, 0, 4, 4);
    let alpha = AtlasMultistreamSegment {
        alpha_segment_flag: true,
        ..segment(9, 0, 0, 4, 4)
    };
    let second_alpha = AtlasMultistreamSegment {
        input_stream_id: 1,
        ..alpha
    };
    assert!(matches!(
        validate_segments(&[alpha], limits),
        Err(AtlasCompositionError::InvalidLayout)
    ));
    assert!(matches!(
        validate_segments(&[alpha, second_alpha, texture], limits),
        Err(AtlasCompositionError::InvalidLayout)
    ));
    assert!(matches!(
        validate_segments(&[texture, texture], limits),
        Err(AtlasCompositionError::InvalidLayout)
    ));
    assert!(matches!(
        Geometry::new(
            [u32::MAX; 2],
            PixelFormat::Yuv444,
            BitDepth::Ten,
            limits,
            true
        ),
        Err(AtlasCompositionError::InvalidLayout)
    ));
    let limited = limits.with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(64));
    assert!(matches!(
        Geometry::new([4; 2], PixelFormat::Yuv444, BitDepth::Ten, limited, false),
        Err(AtlasCompositionError::Limit(_))
    ));
    let hdr = DerivedColorInfo {
        code_points: ColorPrimariesTriple {
            color_primaries: 9,
            transfer_characteristics: 16,
            matrix_coefficients: 9,
        },
        full_range: false,
    };
    assert!(!compatible_color(hdr));
}

fn oracle_sinc_f32(x: f32) -> f32 {
    if x == 0.0 {
        return 1.0;
    }
    let px = std::f32::consts::PI * x;
    px.sin() / px
}

fn oracle_lanczos3_f32(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 3.0 {
        oracle_sinc_f32(ax) * oracle_sinc_f32(ax * (1.0f32 / 3.0f32))
    } else {
        0.0
    }
}

fn oracle_sinc_f64(x: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    let px = std::f64::consts::PI * x;
    px.sin() / px
}

fn oracle_lanczos3_f64(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 3.0 {
        oracle_sinc_f64(ax) * oracle_sinc_f64(ax / 3.0)
    } else {
        0.0
    }
}

fn oracle_quantize_q15(weights: &[f32]) -> Vec<i16> {
    let mut qs: Vec<f64> = weights
        .iter()
        .map(|&w| (f64::from(w) * 32768.0).round().clamp(-32768.0, 32767.0))
        .collect();
    let mut residual = 32768.0 - qs.iter().sum::<f64>();
    if residual != 0.0 && !qs.is_empty() {
        let mut order: Vec<usize> = (0..qs.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            qs[b]
                .abs()
                .partial_cmp(&qs[a].abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for i in order {
            let delta = if residual > 0.0 {
                residual.min(32767.0 - qs[i])
            } else {
                residual.max(-32768.0 - qs[i])
            };
            qs[i] += delta;
            residual -= delta;
            if residual == 0.0 {
                break;
            }
        }
    }
    qs.into_iter().map(|v| v as i16).collect()
}

fn oracle_spline36_f32(x: f32) -> f32 {
    let x = x.abs();
    if x >= 3.0 {
        0.0
    } else if x < 1.0 {
        ((13.0 / 11.0 * x - 453.0 / 209.0) * x - 3.0 / 209.0) * x + 1.0
    } else if x < 2.0 {
        let t = x - 1.0;
        ((-6.0 / 11.0 * t + 270.0 / 209.0) * t - 156.0 / 209.0) * t
    } else {
        let t = x - 2.0;
        ((1.0 / 11.0 * t - 45.0 / 209.0) * t + 26.0 / 209.0) * t
    }
}

fn oracle_weights_q15(
    in_size: usize,
    out_size: usize,
    filter: AtlasResamplingFilter,
) -> Vec<(usize, Vec<i16>)> {
    match filter.function() {
        ResamplingFunction::Nearest => Vec::new(),
        ResamplingFunction::Bilinear => {
            if in_size < out_size {
                let scale = in_size as f64 / out_size as f64;
                let last = in_size - 1;
                (0..out_size)
                    .map(|i| {
                        let center = ((i as f64 + 0.5) * scale - 0.5).clamp(0.0, last as f64);
                        let left = center.floor() as usize;
                        let frac = center - left as f64;
                        if left == last || frac == 0.0 {
                            (left, oracle_quantize_q15(&[1.0]))
                        } else {
                            (
                                left,
                                oracle_quantize_q15(&[(1.0 - frac) as f32, frac as f32]),
                            )
                        }
                    })
                    .collect()
            } else {
                let denom = 2 * out_size as i128;
                let support = 2 * in_size as i128;
                (0..out_size)
                    .map(|i| {
                        let center_num = (2 * i as i128 + 1) * in_size as i128 - out_size as i128;
                        let lower = center_num - support;
                        let start = if lower < 0 {
                            0
                        } else {
                            (lower / denom + 1) as usize
                        };
                        let end = ((center_num + support + denom - 1) / denom).min(in_size as i128)
                            as usize;
                        let vals: Vec<f64> = (start..end)
                            .map(|k| (support - (center_num - k as i128 * denom).abs()) as f64)
                            .collect();
                        let inv = vals.iter().sum::<f64>().recip();
                        let ws: Vec<f32> = vals.iter().map(|&v| (v * inv) as f32).collect();
                        (start, oracle_quantize_q15(&ws))
                    })
                    .collect()
            }
        }
        ResamplingFunction::Lanczos3 | ResamplingFunction::Spline36 => {
            let kernel = if filter.function() == ResamplingFunction::Lanczos3 {
                oracle_lanczos3_f32
            } else {
                oracle_spline36_f32
            };
            let denom = 2 * out_size as i128;
            let support = if in_size > out_size {
                6 * in_size as i128
            } else {
                6 * out_size as i128
            };
            let cutoff = (in_size as f64 / out_size as f64).max(1.0);
            let fscale = (1.0f64 / cutoff) as f32;
            (0..out_size)
                .map(|i| {
                    let center_num = (2 * i as i128 + 1) * in_size as i128 - out_size as i128;
                    let lower = center_num - support;
                    let start = if lower < 0 {
                        0
                    } else {
                        (lower / denom + 1) as usize
                    };
                    let end =
                        ((center_num + support + denom - 1) / denom).min(in_size as i128) as usize;
                    let vals: Vec<f64> = (start..end)
                        .map(|k| {
                            let dx =
                                ((k as i128 * denom - center_num) as f64 / denom as f64) as f32;
                            f64::from(kernel(dx.abs() * fscale))
                        })
                        .collect();
                    let inv = vals.iter().sum::<f64>().recip();
                    let ws: Vec<f32> = vals.iter().map(|&v| (v * inv) as f32).collect();
                    if let (Some(first), Some(last)) = (
                        ws.iter().position(|&w| w != 0.0),
                        ws.iter().rposition(|&w| w != 0.0),
                    ) {
                        (start + first, oracle_quantize_q15(&ws[first..=last]))
                    } else {
                        (start, oracle_quantize_q15(&ws))
                    }
                })
                .collect()
        }
        other => panic!("unsupported oracle filter {other:?}"),
    }
}

fn oracle_resample_q15(
    src: &[u16],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    filter: AtlasResamplingFilter,
    bits: u8,
) -> Vec<u16> {
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    let max_val = (1i32 << bits) - 1;
    let mut cur = src.to_vec();
    let mut cur_h = src_h;
    if cur_h != dst_h {
        let vw = oracle_weights_q15(cur_h, dst_h, filter);
        let mut out = vec![0u16; src_w * dst_h];
        for (y, (start, qs)) in vw.iter().enumerate() {
            for x in 0..src_w {
                let mut acc = 16384i32;
                for (j, &q) in qs.iter().enumerate() {
                    acc += i32::from(cur[(start + j) * src_w + x]) * i32::from(q);
                }
                out[y * src_w + x] = (acc >> 15).clamp(0, max_val) as u16;
            }
        }
        cur = out;
        cur_h = dst_h;
    }
    if src_w != dst_w {
        let hw = oracle_weights_q15(src_w, dst_w, filter);
        let mut out = vec![0u16; dst_w * cur_h];
        for y in 0..cur_h {
            for (x, (start, qs)) in hw.iter().enumerate() {
                let mut acc = 16384i32;
                for (j, &q) in qs.iter().enumerate() {
                    acc += i32::from(cur[y * src_w + start + j]) * i32::from(q);
                }
                out[y * dst_w + x] = (acc >> 15).clamp(0, max_val) as u16;
            }
        }
        cur = out;
    }
    cur
}

fn oracle_lanczos3_1d_f64(src: &[u16], dst_len: usize, bits: u8) -> Vec<f64> {
    let src_len = src.len();
    let scale = src_len as f64 / dst_len as f64;
    let cutoff = scale.max(1.0);
    let radius = 3.0 * cutoff;
    let max_val = ((1u32 << bits) - 1) as f64;
    (0..dst_len)
        .map(|i| {
            let center = (i as f64 + 0.5) * scale - 0.5;
            let mut sum = 0.0;
            let mut wsum = 0.0;
            for (k, &s) in src.iter().enumerate() {
                let dx = (k as f64 - center).abs();
                if dx < radius {
                    let w = oracle_lanczos3_f64(dx / cutoff);
                    sum += f64::from(s) * w;
                    wsum += w;
                }
            }
            (sum / wsum).clamp(0.0, max_val)
        })
        .collect()
}

fn run_single_plane_filter<T: resample::ResampleSample + Into<u16>>(
    filter: AtlasResamplingFilter,
    source: PlaneRef<'_, T>,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u16> {
    let rect = source.visible_rect();
    let mut cache = resample::PlanCache::default();
    let mut scratch = Storage::default();
    let mut out = vec![T::default(); dst_w as usize * dst_h as usize];
    if rect.width() == dst_w as usize && rect.height() == dst_h as usize {
        for y in 0..dst_h as usize {
            let row = &source.samples()[(rect.y() + y) * source.stride_samples() + rect.x()..]
                [..rect.width()];
            out[y * dst_w as usize..][..dst_w as usize].copy_from_slice(row);
        }
        return out.into_iter().map(Into::into).collect();
    }
    let key = resample::PlanKey {
        filter,
        depth: T::DEPTH,
        src_w: rect.width() as u32,
        src_h: rect.height() as u32,
        dst_w,
        dst_h,
    };
    let _ = resample::estimate_plan(key).unwrap();
    cache.ensure_for_test(key).unwrap();
    resample::resample_plane(
        &cache,
        filter,
        source,
        &mut out,
        0,
        0,
        dst_w,
        dst_h,
        dst_w as usize,
        &mut scratch,
    )
    .unwrap();
    out.into_iter().map(Into::into).collect()
}

#[test]
fn lanczos3_fractional_impulse_qualification_matches_independent_oracle() {
    let mut src_15 = vec![0u16; 15];
    src_15[12] = 1023;
    let ideal_15 = oracle_lanczos3_1d_f64(&src_15, 10, 10);
    assert!(
        (ideal_15[5] - 2.248_733).abs() < 1e-3,
        "ideal={}",
        ideal_15[5]
    );
    let actual_h =
        run_single_plane_filter(AtlasResamplingFilter::LANCZOS3, view(&src_15, 15, 1), 10, 1);
    let oracle_h = oracle_resample_q15(&src_15, 15, 1, 10, 1, AtlasResamplingFilter::LANCZOS3, 10);
    assert_eq!(actual_h, oracle_h);
    assert_eq!(actual_h[5], 2);
    let actual_v =
        run_single_plane_filter(AtlasResamplingFilter::LANCZOS3, view(&src_15, 1, 15), 1, 10);
    assert_eq!(actual_v, oracle_h);
    assert_eq!(actual_v[5], 2);
    let mut src_2d = vec![0u16; 15 * 15];
    for y in 0..15 {
        src_2d[y * 15 + 12] = 1023;
    }
    let actual_2d = run_single_plane_filter(
        AtlasResamplingFilter::LANCZOS3,
        view(&src_2d, 15, 15),
        10,
        10,
    );
    let oracle_2d =
        oracle_resample_q15(&src_2d, 15, 15, 10, 10, AtlasResamplingFilter::LANCZOS3, 10);
    assert_eq!(actual_2d, oracle_2d);
    assert_eq!(actual_2d[5 * 10 + 5], 2);
    let mut src_14 = vec![0u16; 14];
    src_14[8] = 1023;
    let actual_14 =
        run_single_plane_filter(AtlasResamplingFilter::LANCZOS3, view(&src_14, 14, 1), 10, 1);
    assert_eq!(
        actual_14,
        oracle_resample_q15(&src_14, 14, 1, 10, 1, AtlasResamplingFilter::LANCZOS3, 10)
    );
    assert_eq!(actual_14[3], 14);
    let mut src_16 = vec![0u16; 16];
    src_16[13] = 1023;
    let actual_16 =
        run_single_plane_filter(AtlasResamplingFilter::LANCZOS3, view(&src_16, 16, 1), 10, 1);
    assert_eq!(
        actual_16,
        oracle_resample_q15(&src_16, 16, 1, 10, 1, AtlasResamplingFilter::LANCZOS3, 10)
    );
    let mut src_10 = vec![0u16; 10];
    src_10[6] = 1023;
    let actual_up =
        run_single_plane_filter(AtlasResamplingFilter::LANCZOS3, view(&src_10, 10, 1), 15, 1);
    assert_eq!(
        actual_up,
        oracle_resample_q15(&src_10, 10, 1, 15, 1, AtlasResamplingFilter::LANCZOS3, 10)
    );
    assert_eq!(actual_up[5], 3);
}

#[test]
fn bilinear_and_lanczos3_planes_match_oracle_across_depths_ratios_and_patterns() {
    let cases = [
        (1usize, 1usize, 7u32, 5u32),
        (1, 9, 5, 3),
        (9, 1, 3, 5),
        (7, 5, 13, 3),
        (15, 11, 10, 17),
        (16, 12, 8, 6),
        (8, 8, 8, 8),
    ];
    for filter in [
        AtlasResamplingFilter::BILINEAR,
        AtlasResamplingFilter::LANCZOS3,
    ] {
        for (sw, sh, dw, dh) in cases {
            let flat8 = vec![173u8; sw * sh];
            let out8 = run_single_plane_filter(filter, view(&flat8, sw, sh), dw, dh);
            assert!(
                out8.iter().all(|&v| v == 173),
                "{filter:?} {sw}x{sh}->{dw}x{dh}"
            );
            let flat10 = vec![777u16; sw * sh];
            let out10 = run_single_plane_filter(filter, view(&flat10, sw, sh), dw, dh);
            assert!(
                out10.iter().all(|&v| v == 777),
                "{filter:?} {sw}x{sh}->{dw}x{dh}"
            );
            let pat8: Vec<u8> = (0..sw * sh)
                .map(|i| match i % 5 {
                    1 | 3 => 255,
                    2 => ((i * 29) % 256) as u8,
                    _ => 0,
                })
                .collect();
            let pat8_u16: Vec<u16> = pat8.iter().map(|&v| u16::from(v)).collect();
            let got8 = run_single_plane_filter(filter, view(&pat8, sw, sh), dw, dh);
            let exp8 = oracle_resample_q15(&pat8_u16, sw, sh, dw as usize, dh as usize, filter, 8);
            assert_eq!(got8, exp8, "{filter:?} 8b {sw}x{sh}->{dw}x{dh}");
            let pat10: Vec<u16> = (0..sw * sh)
                .map(|i| match i % 5 {
                    1 | 3 => 1023,
                    2 => ((i * 113) % 1024) as u16,
                    _ => 0,
                })
                .collect();
            let got10 = run_single_plane_filter(filter, view(&pat10, sw, sh), dw, dh);
            let exp10 = oracle_resample_q15(&pat10, sw, sh, dw as usize, dh as usize, filter, 10);
            assert_eq!(got10, exp10, "{filter:?} 10b {sw}x{sh}->{dw}x{dh}");
        }
    }
    let step8 = [16u8, 16, 16, 16, 235, 235, 235, 235];
    let up8 = run_single_plane_filter(AtlasResamplingFilter::LANCZOS3, view(&step8, 8, 1), 16, 1);
    assert!(
        up8.iter().any(|&v| v < 16),
        "expected undershoot below 16: {up8:?}"
    );
    assert!(
        up8.iter().any(|&v| v > 235),
        "expected overshoot above 235: {up8:?}"
    );
    assert!(up8.iter().all(|&v| v <= 255));
    let step10 = [64u16, 64, 64, 64, 940, 940, 940, 940];
    let up10 = run_single_plane_filter(AtlasResamplingFilter::LANCZOS3, view(&step10, 8, 1), 16, 1);
    assert!(
        up10.iter().any(|&v| v < 64),
        "expected undershoot below 64: {up10:?}"
    );
    assert!(
        up10.iter().any(|&v| v > 940),
        "expected overshoot above 940: {up10:?}"
    );
    assert!(up10.iter().all(|&v| v <= 1023));
}

#[test]
fn cropped_strided_padding_never_enters_filter_support() {
    let (vis_w, vis_h) = (7usize, 5usize);
    let (off_x, off_y, stride, total_h) = (3usize, 2usize, 16usize, 10usize);
    let mut padded8_lo = vec![0u8; stride * total_h];
    let mut padded8_hi = vec![255u8; stride * total_h];
    let mut padded10_lo = vec![0u16; stride * total_h];
    let mut padded10_hi = vec![1023u16; stride * total_h];
    let mut tight8 = vec![0u8; vis_w * vis_h];
    let mut tight10 = vec![0u16; vis_w * vis_h];
    for y in 0..vis_h {
        for x in 0..vis_w {
            let v8 = ((y * 37 + x * 19 + 41) % 256) as u8;
            let v10 = ((y * 131 + x * 73 + 97) % 1024) as u16;
            tight8[y * vis_w + x] = v8;
            tight10[y * vis_w + x] = v10;
            let idx = (off_y + y) * stride + off_x + x;
            padded8_lo[idx] = v8;
            padded8_hi[idx] = v8;
            padded10_lo[idx] = v10;
            padded10_hi[idx] = v10;
        }
    }
    let rect = PlaneRect::new(off_x, off_y, vis_w, vis_h).unwrap();
    for filter in [
        AtlasResamplingFilter::BILINEAR,
        AtlasResamplingFilter::LANCZOS3,
    ] {
        for (dw, dh) in [(11u32, 9u32), (5, 3)] {
            let base8 = run_single_plane_filter(filter, view(&tight8, vis_w, vis_h), dw, dh);
            let lo8 = run_single_plane_filter(
                filter,
                PlaneRef::new(&padded8_lo, stride, rect).unwrap(),
                dw,
                dh,
            );
            let hi8 = run_single_plane_filter(
                filter,
                PlaneRef::new(&padded8_hi, stride, rect).unwrap(),
                dw,
                dh,
            );
            assert_eq!(lo8, base8);
            assert_eq!(hi8, base8);
            let base10 = run_single_plane_filter(filter, view(&tight10, vis_w, vis_h), dw, dh);
            let lo10 = run_single_plane_filter(
                filter,
                PlaneRef::new(&padded10_lo, stride, rect).unwrap(),
                dw,
                dh,
            );
            let hi10 = run_single_plane_filter(
                filter,
                PlaneRef::new(&padded10_hi, stride, rect).unwrap(),
                dw,
                dh,
            );
            assert_eq!(lo10, base10);
            assert_eq!(hi10, base10);
        }
    }
}

#[test]
fn filtered_clipping_chroma_shifts_and_cross_depth_alpha_match_full_segment_policy() {
    let backend = resolve_backend(SimdPolicy::Auto).unwrap().backend();
    let src: Vec<u16> = (0..9 * 7).map(|i| ((i * 53 + 17) % 1024) as u16).collect();
    let full_seg = segment(0, 6, 4, 15, 11);
    for filter in [
        AtlasResamplingFilter::BILINEAR,
        AtlasResamplingFilter::LANCZOS3,
    ] {
        let mut cache = resample::PlanCache::default();
        cache
            .ensure_for_test(resample::PlanKey {
                filter,
                depth: BitDepth::Ten,
                src_w: 9,
                src_h: 7,
                dst_w: 15,
                dst_h: 11,
            })
            .unwrap();
        let mut temp = Storage::default();
        let mut alpha_row = Storage::default();
        let mut scale_scratch = Storage::default();
        let big_g = Geometry {
            size: [24, 18],
            chroma: [24, 18],
            depth: BitDepth::Ten,
            format: PixelFormat::Yuv444,
            samples: 24 * 18 * 3,
        };
        let mut big_canvas = vec![64u16; 24 * 18];
        render::paint_filtered(
            backend,
            &mut big_canvas,
            &mut [],
            &mut alpha_row,
            big_g,
            PlaneId::Y,
            &full_seg,
            view(&src, 9, 7),
            None,
            filter,
            &cache,
            &mut temp,
            &mut scale_scratch,
        )
        .unwrap();
        let clip_g = Geometry {
            size: [14, 10],
            chroma: [14, 10],
            depth: BitDepth::Ten,
            format: PixelFormat::Yuv444,
            samples: 14 * 10 * 3,
        };
        let mut clip_canvas = vec![64u16; 14 * 10];
        render::paint_filtered(
            backend,
            &mut clip_canvas,
            &mut [],
            &mut alpha_row,
            clip_g,
            PlaneId::Y,
            &full_seg,
            view(&src, 9, 7),
            None,
            filter,
            &cache,
            &mut temp,
            &mut scale_scratch,
        )
        .unwrap();
        for y in 0..10 {
            assert_eq!(
                &clip_canvas[y * 14..(y + 1) * 14],
                &big_canvas[y * 24..y * 24 + 14],
                "{filter:?} clipped row {y} drifted"
            );
        }
        let mut untouched = vec![99u16; 14 * 10];
        let off_canvas = segment(0, 14, 0, 15, 11);
        render::paint_filtered(
            backend,
            &mut untouched,
            &mut [],
            &mut alpha_row,
            clip_g,
            PlaneId::Y,
            &off_canvas,
            view(&src, 9, 7),
            None,
            filter,
            &cache,
            &mut temp,
            &mut scale_scratch,
        )
        .unwrap();
        assert!(untouched.iter().all(|&v| v == 99));
        let g420 = Geometry {
            size: [14, 10],
            chroma: [7, 5],
            depth: BitDepth::Ten,
            format: PixelFormat::Yuv420,
            samples: 14 * 10 + 2 * 7 * 5,
        };
        let mut chroma_untouched = vec![512u16; 7 * 5];
        let narrow = segment(0, 2, 2, 1, 4);
        render::paint_filtered(
            backend,
            &mut chroma_untouched,
            &mut [],
            &mut alpha_row,
            g420,
            PlaneId::U,
            &narrow,
            view(&[100u16; 4], 2, 2),
            None,
            filter,
            &cache,
            &mut temp,
            &mut scale_scratch,
        )
        .unwrap();
        assert!(chroma_untouched.iter().all(|&v| v == 512));
    }
    for filter in [
        AtlasResamplingFilter::BILINEAR,
        AtlasResamplingFilter::LANCZOS3,
    ] {
        let g422 = Geometry {
            size: [16, 6],
            chroma: [8, 6],
            depth: BitDepth::Ten,
            format: PixelFormat::Yuv422,
            samples: 16 * 6 + 2 * 8 * 6,
        };
        let alpha_src = [0u8, 0, 0, 255, 255, 255];
        let alpha_resized = run_single_plane_filter(filter, view(&alpha_src, 6, 1), 10, 4);
        let alpha_resized_u8: Vec<u8> = alpha_resized.iter().map(|&v| v as u8).collect();
        let tex_src = [220u16; 8 * 4];
        let mut cache = resample::PlanCache::default();
        cache
            .ensure_for_test(resample::PlanKey {
                filter,
                depth: BitDepth::Ten,
                src_w: 8,
                src_h: 4,
                dst_w: 6,
                dst_h: 6,
            })
            .unwrap();
        let mut dest = vec![20u16; 8 * 6];
        let mut row_scratch = vec![0u16; 16];
        let mut alpha_row = Storage::default();
        let mut temp = Storage::default();
        let mut scale_scratch = Storage::default();
        let tex_seg = segment(1, 2, 0, 12, 6);
        let alpha_seg = segment(0, 4, 1, 10, 4);
        let mask = PictureSamples::Eight(view(&alpha_resized_u8, 10, 4));
        render::paint_filtered(
            backend,
            &mut dest,
            &mut row_scratch,
            &mut alpha_row,
            g422,
            PlaneId::U,
            &tex_seg,
            view(&tex_src, 8, 4),
            Some((&alpha_seg, mask)),
            filter,
            &cache,
            &mut temp,
            &mut scale_scratch,
        )
        .unwrap();
        for y in 0..6usize {
            for cx in 0..6usize {
                let gx = 2 + (cx << 1);
                let expected = if (1..5).contains(&y) && (4..14).contains(&gx) {
                    let a = u32::from(alpha_resized_u8[(y - 1) * 10 + (gx - 4)]);
                    ((20 * (256 - a) + 220 * a + 128) / 256) as u16
                } else {
                    220
                };
                assert_eq!(dest[y * 8 + 1 + cx], expected, "{filter:?} at ({cx},{y})");
            }
        }
    }
}

#[test]
fn compositor_filter_changes_limits_and_reconfiguration_stay_bounded() {
    use splot_core::stream_reader::TemporalUnitReader;
    use splot_parallel::ThreadCount;
    let stream8 = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"
    );
    let stream10 = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-atlas-multistream-side-by-side-10bit.obu"
    );
    let decode = |bytes: &[u8]| -> Vec<Picture> {
        let mut decoder = crate::Decoder::new(
            crate::DecoderSettings::default().with_threads(ThreadCount::from(1usize)),
        )
        .unwrap();
        let mut units = TemporalUnitReader::new(bytes);
        let mut pics = Vec::new();
        let mut pts = 0i64;
        while let Some(unit) = units.next_temporal_unit().unwrap() {
            let props = crate::DataProps::default().with_pts(pts);
            pts += 1;
            let _ = decoder.send_data(unit.bytes, props).unwrap();
            while let Some(p) = decoder.get_picture().unwrap() {
                pics.push(p);
            }
        }
        decoder.drain();
        while let Some(p) = decoder.get_picture().unwrap() {
            pics.push(p);
        }
        pics
    };
    let pics8 = decode(stream8);
    let pics10 = decode(stream10);
    let layout8 = pics8[0]
        .atlas_associations()
        .iter()
        .find(|a| a.scope.is_global())
        .and_then(|a| a.layout.as_ref())
        .unwrap();
    let layout10_identity = pics10[0]
        .atlas_associations()
        .iter()
        .find(|a| a.scope.is_global())
        .and_then(|a| a.layout.as_ref())
        .unwrap();
    let before_y = match pics8[1].plane(PlaneId::Y).unwrap() {
        PictureSamples::Eight(p) => p.samples().to_vec(),
        PictureSamples::Ten(_) => unreachable!(),
    };
    let mut comp = AtlasCompositor::new(DecodeLimits::default());
    assert_eq!(comp.resampling_filter(), AtlasResamplingFilter::NEAREST);
    let mut nearest_raw = Vec::new();
    comp.compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]])
        .unwrap()
        .write_raw(&mut nearest_raw)
        .unwrap();
    assert_eq!(comp.plans.len(), 0);
    comp.set_resampling_filter(AtlasResamplingFilter::LANCZOS3);
    assert_eq!(comp.resampling_filter(), AtlasResamplingFilter::LANCZOS3);
    comp.compose(
        layout10_identity,
        pics10[0].props().pts,
        &[&pics10[0], &pics10[1]],
    )
    .unwrap();
    assert_eq!(comp.plans.len(), 0);
    let mut lanczos_raw = Vec::new();
    comp.compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]])
        .unwrap()
        .write_raw(&mut lanczos_raw)
        .unwrap();
    assert!(comp.plans.len() > 0);
    assert_ne!(lanczos_raw, nearest_raw);
    comp.compose(
        layout10_identity,
        pics10[0].props().pts,
        &[&pics10[0], &pics10[1]],
    )
    .unwrap();
    assert_eq!(comp.plans.len(), 0);
    comp.compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]])
        .unwrap();
    assert!(comp.plans.len() > 0);
    comp.set_resampling_filter(AtlasResamplingFilter::BILINEAR);
    assert_eq!(comp.plans.len(), 0);
    let mut bilinear_raw = Vec::new();
    comp.compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]])
        .unwrap()
        .write_raw(&mut bilinear_raw)
        .unwrap();
    assert!(comp.plans.len() > 0);
    assert_ne!(bilinear_raw, lanczos_raw);
    comp.set_resampling_filter(AtlasResamplingFilter::NEAREST);
    assert_eq!(comp.plans.len(), 0);
    let mut nearest_again = Vec::new();
    comp.compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]])
        .unwrap()
        .write_raw(&mut nearest_again)
        .unwrap();
    assert_eq!(nearest_again, nearest_raw);
    assert_eq!(comp.plans.len(), 0);
    let tight =
        DecodeLimits::default().with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(16 * 1024));
    let mut comp_tight = AtlasCompositor::new(tight);
    assert!(
        comp_tight
            .compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]])
            .is_ok()
    );
    comp_tight.set_resampling_filter(AtlasResamplingFilter::LANCZOS3);
    assert!(matches!(
        comp_tight.compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]]),
        Err(AtlasCompositionError::Limit(_))
    ));
    let transition_limit: u64 = 40 * 1024;
    let mut comp_transition = AtlasCompositor::new(
        DecodeLimits::default()
            .with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(transition_limit)),
    );
    comp_transition
        .compose(
            layout10_identity,
            pics10[0].props().pts,
            &[&pics10[0], &pics10[1]],
        )
        .unwrap();
    let ten_bit_canvas_bytes = comp_transition.canvas.capacity_bytes();
    assert!(ten_bit_canvas_bytes >= 27_648);
    comp_transition.set_resampling_filter(AtlasResamplingFilter::BILINEAR);
    comp_transition
        .compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]])
        .unwrap();
    let retained_buffers = comp_transition.canvas.capacity_bytes()
        + comp_transition.alpha.capacity_bytes()
        + comp_transition.plane_temp.capacity_bytes()
        + comp_transition.alpha_plane.capacity_bytes()
        + comp_transition.scale_scratch.capacity_bytes();
    assert!(
        (retained_buffers as u64) <= transition_limit,
        "retained buffers {retained_buffers} exceeded transition limit {transition_limit}"
    );
    assert!(comp_transition.canvas.capacity_bytes() < ten_bit_canvas_bytes);
    let after_y = match pics8[1].plane(PlaneId::Y).unwrap() {
        PictureSamples::Eight(p) => p.samples().to_vec(),
        PictureSamples::Ten(_) => unreachable!(),
    };
    assert_eq!(after_y, before_y);
}

#[test]
fn passthrough_filters_roundtrip_and_preserve_dc_across_depths() {
    let supported = AtlasResamplingFilter::supported();
    assert!(supported.len() >= 53);
    assert_eq!(supported[0], AtlasResamplingFilter::NEAREST);
    assert_eq!(
        AtlasResamplingFilter::default(),
        AtlasResamplingFilter::NEAREST
    );
    assert_eq!(
        "lanczos".parse::<AtlasResamplingFilter>().unwrap(),
        AtlasResamplingFilter::LANCZOS3
    );
    assert_eq!(
        "Spline36".parse::<AtlasResamplingFilter>().unwrap(),
        AtlasResamplingFilter::SPLINE36
    );
    assert_eq!(
        "spline_36".parse::<AtlasResamplingFilter>().unwrap(),
        AtlasResamplingFilter::SPLINE36
    );
    assert_eq!(
        "mitchell-netravalli"
            .parse::<AtlasResamplingFilter>()
            .unwrap(),
        AtlasResamplingFilter::from(ResamplingFunction::MitchellNetravalli)
    );
    assert_eq!(
        AtlasResamplingFilter::from(ResamplingFunction::BSpline).to_string(),
        "b-spline"
    );
    assert!("not-a-filter".parse::<AtlasResamplingFilter>().is_err());
    assert!("".parse::<AtlasResamplingFilter>().is_err());
    let flat8 = vec![128u8; 16 * 12];
    let flat10 = vec![512u16; 16 * 12];
    let flat8_small = vec![128u8; 10 * 8];
    let flat10_small = vec![512u16; 10 * 8];
    for &filter in &supported {
        let name = filter.to_string();
        assert_eq!(
            name.parse::<AtlasResamplingFilter>().unwrap(),
            filter,
            "roundtrip failed for {name}"
        );
        if filter.is_nearest() {
            continue;
        }
        let down8 = run_single_plane_filter(filter, view(&flat8, 16, 12), 10, 8);
        assert!(
            down8.iter().all(|&v| v == 128),
            "{name} 8b downscale broke DC"
        );
        let up8 = run_single_plane_filter(filter, view(&flat8_small, 10, 8), 16, 12);
        assert!(up8.iter().all(|&v| v == 128), "{name} 8b upscale broke DC");
        let down10 = run_single_plane_filter(filter, view(&flat10, 16, 12), 10, 8);
        assert!(
            down10.iter().all(|&v| v == 512),
            "{name} 10b downscale broke DC"
        );
        let up10 = run_single_plane_filter(filter, view(&flat10_small, 10, 8), 16, 12);
        assert!(
            up10.iter().all(|&v| v == 512),
            "{name} 10b upscale broke DC"
        );
    }
}

#[test]
fn spline36_downscale_antialiasing_and_fractional_oracle_match_reference() {
    let filter = AtlasResamplingFilter::from(ResamplingFunction::Spline36);
    let nyquist: Vec<u16> = (0..20).map(|i| if i % 2 == 0 { 0 } else { 1000 }).collect();
    let down = run_single_plane_filter(filter, view(&nyquist, 20, 1), 10, 1);
    let expected_down = oracle_resample_q15(&nyquist, 20, 1, 10, 1, filter, 10);
    assert_eq!(down, expected_down);
    for (i, &sample) in down[2..8].iter().enumerate() {
        assert!(
            (450..=550).contains(&sample),
            "Spline36 20->10 dst[{}] = {sample} did not low-pass filter Nyquist",
            i + 2
        );
    }
    let mut impulse_15 = vec![0u16; 15];
    impulse_15[12] = 1023;
    let frac = run_single_plane_filter(filter, view(&impulse_15, 15, 1), 10, 1);
    let expected_frac = oracle_resample_q15(&impulse_15, 15, 1, 10, 1, filter, 10);
    assert_eq!(frac, expected_frac);
    let pattern8: Vec<u8> = (0..15 * 11).map(|i| ((i * 53 + 17) % 256) as u8).collect();
    let pattern8_u16: Vec<u16> = pattern8.iter().map(|&v| u16::from(v)).collect();
    let got8 = run_single_plane_filter(filter, view(&pattern8, 15, 11), 10, 17);
    let expected8 = oracle_resample_q15(&pattern8_u16, 15, 11, 10, 17, filter, 8);
    assert_eq!(got8, expected8);
}

#[test]
fn prepare_filtered_releases_oversized_canvas_when_transient_plan_memory_exceeds_limit() {
    use splot_core::stream_reader::TemporalUnitReader;
    use splot_parallel::ThreadCount;
    let stream8 = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"
    );
    let mut decoder = crate::Decoder::new(
        crate::DecoderSettings::default().with_threads(ThreadCount::from(1usize)),
    )
    .unwrap();
    let mut units = TemporalUnitReader::new(stream8.as_slice());
    let mut pics = Vec::new();
    let mut pts = 0i64;
    while let Some(unit) = units.next_temporal_unit().unwrap() {
        let _ = decoder
            .send_data(unit.bytes, crate::DataProps::default().with_pts(pts))
            .unwrap();
        pts += 1;
        while let Some(p) = decoder.get_picture().unwrap() {
            pics.push(p);
        }
    }
    decoder.drain();
    while let Some(p) = decoder.get_picture().unwrap() {
        pics.push(p);
    }
    let layout = pics[0]
        .atlas_associations()
        .iter()
        .find(|a| a.scope.is_global())
        .and_then(|a| a.layout.as_ref())
        .unwrap();
    let (AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info)) =
        &layout.atlas.mode_info
    else {
        panic!("expected multistream layout");
    };
    let mut frames: [Option<&Picture>; 31] = [None; 31];
    for pic in [&pics[0], &pics[1]] {
        frames[usize::from(pic.extended_layer_id().get())] = Some(pic);
    }
    let (geometry, base_bytes) = Geometry::new_with_bytes(
        [info.width, info.height],
        pics[1].pixel_format(),
        pics[1].bit_depth(),
        DecodeLimits::default(),
        true,
    )
    .unwrap();
    let mask_bytes = 2 * geometry.size[0] as usize;
    let filter = AtlasResamplingFilter::LANCZOS3;
    let keys = [
        resample::PlanKey {
            filter,
            depth: BitDepth::Eight,
            src_w: 64,
            src_h: 64,
            dst_w: 64,
            dst_h: 48,
        },
        resample::PlanKey {
            filter,
            depth: BitDepth::Eight,
            src_w: 80,
            src_h: 64,
            dst_w: 100,
            dst_h: 64,
        },
        resample::PlanKey {
            filter,
            depth: BitDepth::Eight,
            src_w: 40,
            src_h: 32,
            dst_w: 50,
            dst_h: 32,
        },
    ];
    let mut retained_plans = 0u64;
    let mut max_transient = 0u64;
    let mut scratch_eight = 0u64;
    for key in keys {
        let est = resample::estimate_plan(key).unwrap();
        retained_plans += est.retained_bytes;
        max_transient = max_transient.max(est.transient_bytes);
        scratch_eight = scratch_eight.max(est.scratch_samples as u64);
    }
    assert!(max_transient >= 2);
    let planned_extra = retained_plans + (100 * 64) + (64 * 48) + scratch_eight;
    let canvas_cap = (base_bytes + max_transient) as usize;
    let limit = (canvas_cap as u64) + (mask_bytes as u64) + planned_extra + max_transient / 2;
    let mut cache = resample::PlanCache::default();
    let mut canvas = Storage::default();
    let _ = canvas.eight(canvas_cap).unwrap();
    assert_eq!(canvas.capacity_bytes(), canvas_cap);
    let mut plane_temp = Storage::default();
    let mut alpha_plane = Storage::default();
    let mut scale_scratch = Storage::default();
    let mut workspace = FilteredWorkspace {
        canvas: &mut canvas,
        plane_temp: &mut plane_temp,
        alpha_plane: &mut alpha_plane,
        scale_scratch: &mut scale_scratch,
        mask_bytes,
    };
    let limits =
        DecodeLimits::default().with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(limit));
    prepare_filtered(
        &mut cache,
        &mut workspace,
        filter,
        info,
        &frames,
        geometry,
        base_bytes,
        limits,
    )
    .unwrap();
    assert_eq!(
        canvas.capacity_bytes(),
        0,
        "retained canvas must be cleared before missing plans allocate transient memory"
    );
    assert_eq!(cache.len(), 3);
}
