// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

mod registered_atlas;
use splot_core::headers::atlas_segment::AtlasMultistreamSegment;
use splot_core::simd::{SimdPolicy, resolve_backend};
use splot_core::stream_reader::TemporalUnitReader;
use splot_parallel::ThreadCount;
use splot_recon::{AtlasSample, ReconSample};

const ATLAS_ALPHA_8: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"
);
const ATLAS_SIDE_BY_SIDE_10: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-atlas-multistream-side-by-side-10bit.obu"
);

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

fn geom(size: [u32; 2], chroma: [u32; 2], depth: BitDepth, format: PixelFormat) -> Geometry {
    let samples = usize::try_from(size[0] * size[1] + 2 * chroma[0] * chroma[1]).unwrap();
    Geometry {
        size,
        chroma,
        depth,
        format,
        samples,
    }
}

fn global_layout(pic: &Picture) -> &AtlasLayout {
    pic.atlas_associations()
        .iter()
        .find(|a| a.scope.is_global())
        .and_then(|a| a.layout.as_ref())
        .unwrap()
}

fn compose_ok(comp: &mut AtlasCompositor, layout: &AtlasLayout, pics: &[Picture]) {
    comp.compose(layout, pics[0].props().pts, &[&pics[0], &pics[1]])
        .unwrap();
}

fn compose_raw(comp: &mut AtlasCompositor, layout: &AtlasLayout, pics: &[Picture]) -> Vec<u8> {
    let mut raw = Vec::new();
    comp.compose(layout, pics[0].props().pts, &[&pics[0], &pics[1]])
        .unwrap()
        .write_raw(&mut raw)
        .unwrap();
    raw
}

fn decode_atlas_fixture(bytes: &[u8], policy: SimdPolicy) -> Vec<Picture> {
    let mut decoder = crate::Decoder::new(
        crate::DecoderSettings::default()
            .with_threads(ThreadCount::from(1usize))
            .with_simd_policy(policy),
    )
    .unwrap();
    let (mut units, mut pictures, mut pts) = (TemporalUnitReader::new(bytes), Vec::new(), 0i64);
    let drain_ready = |dec: &mut crate::Decoder, out: &mut Vec<Picture>| {
        while let Some(picture) = dec.get_picture().unwrap() {
            out.push(picture);
        }
    };
    while let Some(unit) = units.next_temporal_unit().unwrap() {
        let props = crate::DataProps::default().with_pts(pts);
        pts += 1;
        while decoder.send_data(unit.bytes, props).unwrap() == crate::SendStatus::Full {
            drain_ready(&mut decoder, &mut pictures);
        }
        drain_ready(&mut decoder, &mut pictures);
    }
    decoder.drain();
    drain_ready(&mut decoder, &mut pictures);
    pictures
}

struct FilterScratch {
    backend: SimdBackend,
    alpha_row: Storage,
    temp: Storage,
    scale: Storage,
}

impl FilterScratch {
    fn new(backend: SimdBackend) -> Self {
        Self {
            backend,
            alpha_row: Storage::default(),
            temp: Storage::default(),
            scale: Storage::default(),
        }
    }

    fn paint_u16(
        &mut self,
        (dest, row_scratch): (&mut [u16], &mut [u16]),
        g: Geometry,
        target: (PlaneId, &AtlasMultistreamSegment, PlaneRef<'_, u16>),
        alpha: Option<(&AtlasMultistreamSegment, PictureSamples<'_>)>,
        cfg: (AtlasResamplingFilter, &resample::PlanCache),
    ) {
        render::paint_filtered(
            self.backend,
            dest,
            row_scratch,
            &mut self.alpha_row,
            g,
            target.0,
            target.1,
            target.2,
            alpha,
            cfg.0,
            cfg.1,
            &mut self.temp,
            &mut self.scale,
        )
        .unwrap();
    }
}

fn oracle_lanczos3_f32(x: f32) -> f32 {
    let sinc = |v: f32| {
        if v == 0.0 {
            1.0
        } else {
            let p = std::f32::consts::PI * v;
            p.sin() / p
        }
    };
    let ax = x.abs();
    if ax < 3.0 {
        sinc(ax) * sinc(ax * (1.0f32 / 3.0f32))
    } else {
        0.0
    }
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

fn oracle_weights_q15(
    in_size: usize,
    out_size: usize,
    filter: AtlasResamplingFilter,
) -> Vec<(usize, Vec<i16>)> {
    let func = filter.function();
    if func == ResamplingFunction::Nearest {
        return Vec::new();
    }
    if func == ResamplingFunction::Bilinear && in_size < out_size {
        let (scale, last) = (in_size as f64 / out_size as f64, in_size - 1);
        return (0..out_size)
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
            .collect();
    }
    let denom = 2 * out_size as i128;
    let support = match func {
        ResamplingFunction::Bilinear => 2 * in_size as i128,
        ResamplingFunction::Lanczos3 | ResamplingFunction::Spline36 => {
            6 * in_size.max(out_size) as i128
        }
        other => panic!("unsupported oracle filter {other:?}"),
    };
    let fscale = (1.0f64 / (in_size as f64 / out_size as f64).max(1.0)) as f32;
    (0..out_size)
        .map(|i| {
            let center_num = (2 * i as i128 + 1) * in_size as i128 - out_size as i128;
            let lower = center_num - support;
            let start = if lower < 0 {
                0
            } else {
                (lower / denom + 1) as usize
            };
            let end = ((center_num + support + denom - 1) / denom).min(in_size as i128) as usize;
            let vals: Vec<f64> = (start..end)
                .map(|k| match func {
                    ResamplingFunction::Bilinear => {
                        (support - (center_num - k as i128 * denom).abs()) as f64
                    }
                    ResamplingFunction::Lanczos3 => f64::from(oracle_lanczos3_f32(
                        (((k as i128 * denom - center_num) as f64 / denom as f64) as f32).abs()
                            * fscale,
                    )),
                    ResamplingFunction::Spline36 => f64::from(oracle_spline36_f32(
                        (((k as i128 * denom - center_num) as f64 / denom as f64) as f32).abs()
                            * fscale,
                    )),
                    _ => unreachable!(),
                })
                .collect();
            let inv = vals.iter().sum::<f64>().recip();
            let ws: Vec<f32> = vals.iter().map(|&v| (v * inv) as f32).collect();
            match (
                ws.iter().position(|&w| w != 0.0),
                ws.iter().rposition(|&w| w != 0.0),
            ) {
                (Some(first), Some(last)) => {
                    (start + first, oracle_quantize_q15(&ws[first..=last]))
                }
                _ => (start, oracle_quantize_q15(&ws)),
            }
        })
        .collect()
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
    let convolve = |cur: &[u16], base: usize, step: usize, qs: &[i16]| -> u16 {
        let acc = qs.iter().enumerate().fold(16_384i32, |a, (j, &q)| {
            a + i32::from(cur[base + j * step]) * i32::from(q)
        });
        (acc >> 15).clamp(0, max_val) as u16
    };
    let (mut cur, mut cur_h) = (src.to_vec(), src_h);
    if cur_h != dst_h {
        let vw = oracle_weights_q15(cur_h, dst_h, filter);
        let mut out = vec![0u16; src_w * dst_h];
        for (y, (start, qs)) in vw.iter().enumerate() {
            for x in 0..src_w {
                out[y * src_w + x] = convolve(&cur, start * src_w + x, src_w, qs);
            }
        }
        (cur, cur_h) = (out, dst_h);
    }
    if src_w != dst_w {
        let hw = oracle_weights_q15(src_w, dst_w, filter);
        let mut out = vec![0u16; dst_w * cur_h];
        for y in 0..cur_h {
            for (x, (start, qs)) in hw.iter().enumerate() {
                out[y * dst_w + x] = convolve(&cur, y * src_w + start, 1, qs);
            }
        }
        cur = out;
    }
    cur
}

fn oracle_lanczos3_1d_f64(src: &[u16], dst_len: usize, bits: u8) -> Vec<f64> {
    let sinc = |x: f64| {
        if x == 0.0 {
            1.0
        } else {
            (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
        }
    };
    let (scale, max_val) = (
        src.len() as f64 / dst_len as f64,
        ((1u32 << bits) - 1) as f64,
    );
    let cutoff = scale.max(1.0);
    (0..dst_len)
        .map(|i| {
            let center = (i as f64 + 0.5) * scale - 0.5;
            let (mut sum, mut wsum) = (0.0, 0.0);
            for (k, &s) in src.iter().enumerate() {
                let ax = (k as f64 - center).abs() / cutoff;
                if ax < 3.0 {
                    let w = sinc(ax) * sinc(ax / 3.0);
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
    let (mut cache, mut scratch) = (resample::PlanCache::default(), Storage::default());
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

fn check_padded<T: resample::ResampleSample + Into<u16>>(
    tight: &[T],
    lo: &[T],
    hi: &[T],
    (vis_w, vis_h): (usize, usize),
    stride: usize,
    rect: PlaneRect,
) {
    for filter in [
        AtlasResamplingFilter::BILINEAR,
        AtlasResamplingFilter::LANCZOS3,
    ] {
        for (dw, dh) in [(11u32, 9u32), (5, 3)] {
            let base = run_single_plane_filter(filter, view(tight, vis_w, vis_h), dw, dh);
            assert_eq!(
                run_single_plane_filter(filter, PlaneRef::new(lo, stride, rect).unwrap(), dw, dh),
                base
            );
            assert_eq!(
                run_single_plane_filter(filter, PlaneRef::new(hi, stride, rect).unwrap(), dw, dh),
                base
            );
        }
    }
}

#[test]
fn placement_alpha_background_and_validation() {
    let backend = resolve_backend(SimdPolicy::Auto).unwrap().backend();
    let g444 = geom([4, 2], [4, 2], BitDepth::Eight, PixelFormat::Yuv444);
    let mut work = Storage::default();
    let (a, b) = ([10u8, 20, 30, 40], [100u8, 110, 120, 130]);
    for (id, delta) in [(PlaneId::Y, 0), (PlaneId::U, 3), (PlaneId::V, 7)] {
        let mut dest = [99u8; 8];
        for (s, data) in [(segment(9, 2, 0, 2, 2), b), (segment(4, 0, 0, 2, 2), a)] {
            render::paint(
                backend,
                &mut dest,
                &mut [],
                &mut work,
                g444,
                id,
                &s,
                view(&data.map(|n| n + delta), 2, 2),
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
            g444,
            PlaneId::Y,
            &s,
            view(&data, 2, 2),
            None,
        )
        .unwrap();
    }
    assert_eq!(dest, [99, 10, 20, 99, 99, 30, 100, 100]);

    let (mut temp, mut dest10) = ([0u16; 8], [20u16; 8]);
    let weights = [0u8, 63, 128, 93, 255, 0, 0, 0, 0, 0];
    render::paint(
        backend,
        &mut dest10,
        &mut temp,
        &mut work,
        geom([8, 4], [4, 2], BitDepth::Ten, PixelFormat::Yuv420),
        PlaneId::U,
        &segment(4, 0, 0, 8, 4),
        view(&[220u16; 8], 4, 2),
        Some((
            &segment(9, 2, 0, 5, 2),
            PictureSamples::Eight(view(&weights, 5, 2)),
        )),
    )
    .unwrap();
    assert_eq!(dest10, [220, 20, 120, 219, 220, 220, 220, 220]);

    let (mut output, source) = ([0u16; 33], (0..701).map(|n| n as u16).collect::<Vec<_>>());
    for width in [1, 7, 130, 389, 1024] {
        let len = (width as usize).min(output.len());
        u16::nearest_atlas_row(backend, &mut output[..len], &source, width, 0, false).unwrap();
        for (i, &sample) in output[..len].iter().enumerate() {
            assert_eq!(sample as usize, i * 701 / width as usize);
        }
    }

    assert_eq!(render::background(None, BitDepth::Eight), [16, 128, 128]);
    assert_eq!(render::background(None, BitDepth::Ten), [64, 512, 512]);
    assert_eq!(
        render::background(Some((235, 16, 16)), BitDepth::Eight),
        [63, 102, 240]
    );

    let limits = DecodeLimits::default();
    let tex = segment(3, 0, 0, 4, 4);
    let alpha = AtlasMultistreamSegment {
        alpha_segment_flag: true,
        ..segment(9, 0, 0, 4, 4)
    };
    let alpha2 = AtlasMultistreamSegment {
        input_stream_id: 1,
        ..alpha
    };
    for segs in [&[alpha][..], &[alpha, alpha2, tex][..], &[tex, tex][..]] {
        assert!(matches!(
            validate_segments(segs, limits),
            Err(AtlasCompositionError::InvalidLayout)
        ));
    }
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
    assert!(!compatible_color(DerivedColorInfo {
        code_points: ColorPrimariesTriple {
            color_primaries: 9,
            transfer_characteristics: 16,
            matrix_coefficients: 9
        },
        full_range: false,
    }));
}

#[test]
fn resampling_oracles_impulse_padding_and_spline36() {
    let lanczos = AtlasResamplingFilter::LANCZOS3;
    for (len, pos, dst, check) in [
        (15usize, 12usize, 10u32, Some((5usize, 2u16))),
        (14, 8, 10, Some((3, 14))),
        (16, 13, 10, None),
        (10, 6, 15, Some((5, 3))),
    ] {
        let mut src = vec![0u16; len];
        src[pos] = 1023;
        if len == 15 {
            let ideal = oracle_lanczos3_1d_f64(&src, 10, 10);
            assert!((ideal[5] - 2.248_733).abs() < 1e-3, "ideal={}", ideal[5]);
        }
        let actual = run_single_plane_filter(lanczos, view(&src, len, 1), dst, 1);
        let oracle = oracle_resample_q15(&src, len, 1, dst as usize, 1, lanczos, 10);
        assert_eq!(actual, oracle);
        if let Some((idx, val)) = check {
            assert_eq!(actual[idx], val);
        }
        if len == 15 {
            let actual_v = run_single_plane_filter(lanczos, view(&src, 1, len), 1, dst);
            assert_eq!((actual_v[5], actual_v), (2, oracle));
        }
    }
    let mut src_2d = vec![0u16; 15 * 15];
    for y in 0..15 {
        src_2d[y * 15 + 12] = 1023;
    }
    let actual_2d = run_single_plane_filter(lanczos, view(&src_2d, 15, 15), 10, 10);
    assert_eq!(
        (actual_2d[5 * 10 + 5], actual_2d),
        (2, oracle_resample_q15(&src_2d, 15, 15, 10, 10, lanczos, 10))
    );

    let cases = [
        (1usize, 1usize, 7u32, 5u32),
        (1, 9, 5, 3),
        (9, 1, 3, 5),
        (7, 5, 13, 3),
        (15, 11, 10, 17),
        (16, 12, 8, 6),
        (8, 8, 8, 8),
    ];
    for filter in [AtlasResamplingFilter::BILINEAR, lanczos] {
        for (sw, sh, dw, dh) in cases {
            assert!(
                run_single_plane_filter(filter, view(&vec![173u8; sw * sh], sw, sh), dw, dh)
                    .iter()
                    .all(|&v| v == 173)
            );
            assert!(
                run_single_plane_filter(filter, view(&vec![777u16; sw * sh], sw, sh), dw, dh)
                    .iter()
                    .all(|&v| v == 777)
            );
            let pat8: Vec<u8> = (0..sw * sh)
                .map(|i| match i % 5 {
                    1 | 3 => 255,
                    2 => ((i * 29) % 256) as u8,
                    _ => 0,
                })
                .collect();
            let pat8_u16: Vec<u16> = pat8.iter().map(|&v| u16::from(v)).collect();
            assert_eq!(
                run_single_plane_filter(filter, view(&pat8, sw, sh), dw, dh),
                oracle_resample_q15(&pat8_u16, sw, sh, dw as usize, dh as usize, filter, 8)
            );
            let pat10: Vec<u16> = (0..sw * sh)
                .map(|i| match i % 5 {
                    1 | 3 => 1023,
                    2 => ((i * 113) % 1024) as u16,
                    _ => 0,
                })
                .collect();
            assert_eq!(
                run_single_plane_filter(filter, view(&pat10, sw, sh), dw, dh),
                oracle_resample_q15(&pat10, sw, sh, dw as usize, dh as usize, filter, 10)
            );
        }
    }
    let up8 = run_single_plane_filter(
        lanczos,
        view(&[16u8, 16, 16, 16, 235, 235, 235, 235], 8, 1),
        16,
        1,
    );
    assert!(
        up8.iter().any(|&v| v < 16)
            && up8.iter().any(|&v| v > 235)
            && up8.iter().all(|&v| v <= 255)
    );
    let up10 = run_single_plane_filter(
        lanczos,
        view(&[64u16, 64, 64, 64, 940, 940, 940, 940], 8, 1),
        16,
        1,
    );
    assert!(
        up10.iter().any(|&v| v < 64)
            && up10.iter().any(|&v| v > 940)
            && up10.iter().all(|&v| v <= 1023)
    );

    let ((vis_w, vis_h), (off_x, off_y, stride, total_h)) =
        ((7usize, 5usize), (3usize, 2usize, 16usize, 10usize));
    let (mut p8_lo, mut p8_hi, mut t8) = (
        vec![0u8; stride * total_h],
        vec![255u8; stride * total_h],
        vec![0u8; vis_w * vis_h],
    );
    let (mut p10_lo, mut p10_hi, mut t10) = (
        vec![0u16; stride * total_h],
        vec![1023u16; stride * total_h],
        vec![0u16; vis_w * vis_h],
    );
    for y in 0..vis_h {
        for x in 0..vis_w {
            let (v8, v10) = (
                ((y * 37 + x * 19 + 41) % 256) as u8,
                ((y * 131 + x * 73 + 97) % 1024) as u16,
            );
            (t8[y * vis_w + x], t10[y * vis_w + x]) = (v8, v10);
            let idx = (off_y + y) * stride + off_x + x;
            (p8_lo[idx], p8_hi[idx], p10_lo[idx], p10_hi[idx]) = (v8, v8, v10, v10);
        }
    }
    let rect = PlaneRect::new(off_x, off_y, vis_w, vis_h).unwrap();
    check_padded(&t8, &p8_lo, &p8_hi, (vis_w, vis_h), stride, rect);
    check_padded(&t10, &p10_lo, &p10_hi, (vis_w, vis_h), stride, rect);

    let spline = AtlasResamplingFilter::from(ResamplingFunction::Spline36);
    let nyquist: Vec<u16> = (0..20).map(|i| if i % 2 == 0 { 0 } else { 1000 }).collect();
    let down = run_single_plane_filter(spline, view(&nyquist, 20, 1), 10, 1);
    assert_eq!(
        down,
        oracle_resample_q15(&nyquist, 20, 1, 10, 1, spline, 10)
    );
    assert!(down[2..8].iter().all(|s| (450..=550).contains(s)));
    let mut imp15 = vec![0u16; 15];
    imp15[12] = 1023;
    assert_eq!(
        run_single_plane_filter(spline, view(&imp15, 15, 1), 10, 1),
        oracle_resample_q15(&imp15, 15, 1, 10, 1, spline, 10)
    );
    let pat8: Vec<u8> = (0..15 * 11).map(|i| ((i * 53 + 17) % 256) as u8).collect();
    let pat8_u16: Vec<u16> = pat8.iter().map(|&v| u16::from(v)).collect();
    assert_eq!(
        run_single_plane_filter(spline, view(&pat8, 15, 11), 10, 17),
        oracle_resample_q15(&pat8_u16, 15, 11, 10, 17, spline, 8)
    );
}

#[test]
fn filtered_clipping_chroma_shifts_and_cross_depth_alpha_match_full_segment_policy() {
    let backend = resolve_backend(SimdPolicy::Auto).unwrap().backend();
    let src: Vec<u16> = (0..9 * 7).map(|i| ((i * 53 + 17) % 1024) as u16).collect();
    let full_seg = segment(0, 6, 4, 15, 11);
    let (big_g, clip_g, g420, g422) = (
        geom([24, 18], [24, 18], BitDepth::Ten, PixelFormat::Yuv444),
        geom([14, 10], [14, 10], BitDepth::Ten, PixelFormat::Yuv444),
        geom([14, 10], [7, 5], BitDepth::Ten, PixelFormat::Yuv420),
        geom([16, 6], [8, 6], BitDepth::Ten, PixelFormat::Yuv422),
    );
    for filter in [
        AtlasResamplingFilter::BILINEAR,
        AtlasResamplingFilter::LANCZOS3,
    ] {
        let (mut cache, mut scratch) =
            (resample::PlanCache::default(), FilterScratch::new(backend));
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
        let (mut big, mut clip, mut untouched, mut chroma_untouched) = (
            vec![64u16; 24 * 18],
            vec![64u16; 14 * 10],
            vec![99u16; 14 * 10],
            vec![512u16; 7 * 5],
        );
        scratch.paint_u16(
            (&mut big, &mut []),
            big_g,
            (PlaneId::Y, &full_seg, view(&src, 9, 7)),
            None,
            (filter, &cache),
        );
        scratch.paint_u16(
            (&mut clip, &mut []),
            clip_g,
            (PlaneId::Y, &full_seg, view(&src, 9, 7)),
            None,
            (filter, &cache),
        );
        for y in 0..10 {
            assert_eq!(
                &clip[y * 14..(y + 1) * 14],
                &big[y * 24..y * 24 + 14],
                "{filter:?} row {y}"
            );
        }
        scratch.paint_u16(
            (&mut untouched, &mut []),
            clip_g,
            (PlaneId::Y, &segment(0, 14, 0, 15, 11), view(&src, 9, 7)),
            None,
            (filter, &cache),
        );
        assert!(untouched.iter().all(|&v| v == 99));
        scratch.paint_u16(
            (&mut chroma_untouched, &mut []),
            g420,
            (
                PlaneId::U,
                &segment(0, 2, 2, 1, 4),
                view(&[100u16; 4], 2, 2),
            ),
            None,
            (filter, &cache),
        );
        assert!(chroma_untouched.iter().all(|&v| v == 512));

        let alpha_u8: Vec<u8> =
            run_single_plane_filter(filter, view(&[0u8, 0, 0, 255, 255, 255], 6, 1), 10, 4)
                .into_iter()
                .map(|v| v as u8)
                .collect();
        let mut cache2 = resample::PlanCache::default();
        cache2
            .ensure_for_test(resample::PlanKey {
                filter,
                depth: BitDepth::Ten,
                src_w: 8,
                src_h: 4,
                dst_w: 6,
                dst_h: 6,
            })
            .unwrap();
        let (mut dest, mut row_scratch) = (vec![20u16; 8 * 6], vec![0u16; 16]);
        let (tex_seg, alpha_seg) = (segment(1, 2, 0, 12, 6), segment(0, 4, 1, 10, 4));
        scratch.paint_u16(
            (&mut dest, &mut row_scratch),
            g422,
            (PlaneId::U, &tex_seg, view(&[220u16; 8 * 4], 8, 4)),
            Some((&alpha_seg, PictureSamples::Eight(view(&alpha_u8, 10, 4)))),
            (filter, &cache2),
        );
        for y in 0..6usize {
            for cx in 0..6usize {
                let gx = 2 + (cx << 1);
                let expected = if (1..5).contains(&y) && (4..14).contains(&gx) {
                    let a = u32::from(alpha_u8[(y - 1) * 10 + (gx - 4)]);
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
fn compositor_filter_changes_limits_passthrough_and_prepare_filtered() {
    let (pics8, pics10) = (
        decode_atlas_fixture(ATLAS_ALPHA_8, SimdPolicy::Auto),
        decode_atlas_fixture(ATLAS_SIDE_BY_SIDE_10, SimdPolicy::Auto),
    );
    let (layout8, layout10) = (global_layout(&pics8[0]), global_layout(&pics10[0]));
    let y8 = |p: &Picture| match p.plane(PlaneId::Y).unwrap() {
        PictureSamples::Eight(v) => v.samples().to_vec(),
        PictureSamples::Ten(_) => unreachable!(),
    };
    let before_y = y8(&pics8[1]);

    let mut comp = AtlasCompositor::new(DecodeLimits::default());
    assert_eq!(comp.resampling_filter(), AtlasResamplingFilter::NEAREST);
    let nearest_raw = compose_raw(&mut comp, layout8, &pics8);
    assert_eq!(comp.plans.len(), 0);
    comp.set_resampling_filter(AtlasResamplingFilter::LANCZOS3);
    assert_eq!(comp.resampling_filter(), AtlasResamplingFilter::LANCZOS3);
    compose_ok(&mut comp, layout10, &pics10);
    assert_eq!(comp.plans.len(), 0);
    let lanczos_raw = compose_raw(&mut comp, layout8, &pics8);
    assert!(comp.plans.len() > 0 && lanczos_raw != nearest_raw);
    compose_ok(&mut comp, layout10, &pics10);
    assert_eq!(comp.plans.len(), 0);
    compose_ok(&mut comp, layout8, &pics8);
    assert!(comp.plans.len() > 0);
    comp.set_resampling_filter(AtlasResamplingFilter::BILINEAR);
    assert_eq!(comp.plans.len(), 0);
    let bilinear_raw = compose_raw(&mut comp, layout8, &pics8);
    assert!(comp.plans.len() > 0 && bilinear_raw != lanczos_raw);
    comp.set_resampling_filter(AtlasResamplingFilter::NEAREST);
    assert_eq!(comp.plans.len(), 0);
    assert_eq!(
        (compose_raw(&mut comp, layout8, &pics8), comp.plans.len()),
        (nearest_raw, 0)
    );

    let tight =
        DecodeLimits::default().with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(16 * 1024));
    let mut comp_tight = AtlasCompositor::new(tight);
    compose_ok(&mut comp_tight, layout8, &pics8);
    comp_tight.set_resampling_filter(AtlasResamplingFilter::LANCZOS3);
    assert!(matches!(
        comp_tight.compose(layout8, pics8[0].props().pts, &[&pics8[0], &pics8[1]]),
        Err(AtlasCompositionError::Limit(_))
    ));

    let transition_limit: u64 = 40 * 1024;
    let mut comp_tr = AtlasCompositor::new(
        DecodeLimits::default()
            .with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(transition_limit)),
    );
    compose_ok(&mut comp_tr, layout10, &pics10);
    let ten_bit_cap = comp_tr.canvas.capacity_bytes();
    assert!(ten_bit_cap >= 27_648);
    comp_tr.set_resampling_filter(AtlasResamplingFilter::BILINEAR);
    compose_ok(&mut comp_tr, layout8, &pics8);
    let retained = comp_tr.canvas.capacity_bytes()
        + comp_tr.alpha.capacity_bytes()
        + comp_tr.plane_temp.capacity_bytes()
        + comp_tr.alpha_plane.capacity_bytes()
        + comp_tr.scale_scratch.capacity_bytes();
    assert!((retained as u64) <= transition_limit && comp_tr.canvas.capacity_bytes() < ten_bit_cap);
    assert_eq!(y8(&pics8[1]), before_y);

    let supported = AtlasResamplingFilter::supported();
    assert!(supported.len() >= 53);
    assert_eq!(
        (supported[0], AtlasResamplingFilter::default()),
        (
            AtlasResamplingFilter::NEAREST,
            AtlasResamplingFilter::NEAREST
        )
    );
    for (s, exp) in [
        ("lanczos", AtlasResamplingFilter::LANCZOS3),
        ("Spline36", AtlasResamplingFilter::SPLINE36),
        ("spline_36", AtlasResamplingFilter::SPLINE36),
        (
            "mitchell-netravalli",
            AtlasResamplingFilter::from(ResamplingFunction::MitchellNetravalli),
        ),
    ] {
        assert_eq!(s.parse::<AtlasResamplingFilter>().unwrap(), exp);
    }
    assert_eq!(
        AtlasResamplingFilter::from(ResamplingFunction::BSpline).to_string(),
        "b-spline"
    );
    assert!(
        "not-a-filter".parse::<AtlasResamplingFilter>().is_err()
            && "".parse::<AtlasResamplingFilter>().is_err()
    );
    let (flat8, flat10, flat8_s, flat10_s) = (
        vec![128u8; 16 * 12],
        vec![512u16; 16 * 12],
        vec![128u8; 10 * 8],
        vec![512u16; 10 * 8],
    );
    for &filter in &supported {
        let name = filter.to_string();
        assert_eq!(
            name.parse::<AtlasResamplingFilter>().unwrap(),
            filter,
            "{name}"
        );
        if filter.is_nearest() {
            continue;
        }
        assert!(
            run_single_plane_filter(filter, view(&flat8, 16, 12), 10, 8)
                .iter()
                .all(|&v| v == 128),
            "{name}"
        );
        assert!(
            run_single_plane_filter(filter, view(&flat8_s, 10, 8), 16, 12)
                .iter()
                .all(|&v| v == 128),
            "{name}"
        );
        assert!(
            run_single_plane_filter(filter, view(&flat10, 16, 12), 10, 8)
                .iter()
                .all(|&v| v == 512),
            "{name}"
        );
        assert!(
            run_single_plane_filter(filter, view(&flat10_s, 10, 8), 16, 12)
                .iter()
                .all(|&v| v == 512),
            "{name}"
        );
    }

    let (AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info)) =
        &layout8.atlas.mode_info
    else {
        panic!("expected multistream layout");
    };
    let mut frames: [Option<&Picture>; 31] = [None; 31];
    for pic in [&pics8[0], &pics8[1]] {
        frames[usize::from(pic.extended_layer_id().get())] = Some(pic);
    }
    let (geometry, base_bytes) = Geometry::new_with_bytes(
        [info.width, info.height],
        pics8[1].pixel_format(),
        pics8[1].bit_depth(),
        DecodeLimits::default(),
        true,
    )
    .unwrap();
    let (mask_bytes, filter) = (
        2 * geometry.size[0] as usize,
        AtlasResamplingFilter::LANCZOS3,
    );
    let (mut retained_plans, mut max_transient, mut scratch_eight) = (0u64, 0u64, 0u64);
    for (src_w, src_h, dst_w, dst_h) in [(64, 64, 64, 48), (80, 64, 100, 64), (40, 32, 50, 32)] {
        let est = resample::estimate_plan(resample::PlanKey {
            filter,
            depth: BitDepth::Eight,
            src_w,
            src_h,
            dst_w,
            dst_h,
        })
        .unwrap();
        retained_plans += est.retained_bytes;
        max_transient = max_transient.max(est.transient_bytes);
        scratch_eight = scratch_eight.max(est.scratch_samples as u64);
    }
    assert!(max_transient >= 2);
    let canvas_cap = (base_bytes + max_transient) as usize;
    let limit = (canvas_cap as u64)
        + (mask_bytes as u64)
        + retained_plans
        + (100 * 64)
        + (64 * 48)
        + scratch_eight
        + max_transient / 2;
    let (mut cache, mut canvas, mut plane_temp, mut alpha_plane, mut scale_scratch) = (
        resample::PlanCache::default(),
        Storage::default(),
        Storage::default(),
        Storage::default(),
        Storage::default(),
    );
    let _ = canvas.eight(canvas_cap).unwrap();
    assert_eq!(canvas.capacity_bytes(), canvas_cap);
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
    assert_eq!((canvas.capacity_bytes(), cache.len()), (0, 3));
}
