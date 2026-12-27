// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint};
use splot_core::obu::{ParsedObu, PayloadStatus};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;

use super::template::tests::scalar_templates;
use super::{
    ActiveFilmGrain, GrainGeometry, SCALING_LUT_LEN, Stripe, apply_film_grain_into_with,
    output_ranges, plane_axis_lengths, round2, scale_lut, scaling_points_for_plane, stripe_count,
    stripe_row_slice,
};
use crate::{
    BitDepth, DecodedFrame, DecodedFrameInfo, FramePlaneSamples, FramePlanes, OutputIndex,
    PixelFormat, Plane, PlaneRect, PlaneSize, ReconSample,
};

mod registered;

pub(super) struct TestRng(pub(super) u64);

impl TestRng {
    pub(super) fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 32) as u32
    }
}

pub(super) fn build_model(
    rng: &mut TestRng,
    lag: u8,
    pts: [bool; 3],
    from_luma: bool,
    fill: u8,
) -> FilmGrainModel {
    let mut model = film_grain_model();
    (model.ar_coeff_lag, model.chroma_scaling_from_luma) = (lag, from_luma);
    (model.num_y_points, model.num_cb_points, model.num_cr_points) =
        (pts[0].into(), pts[1].into(), pts[2].into());
    model.grain_scale_shift = (rng.next() % 4) as u8;
    let y_taps = 2 * usize::from(lag) * (usize::from(lag) + 1);
    let mut coeffs = |active: bool, count: usize| -> Vec<i32> {
        (0..if active { count } else { 0 })
            .map(|idx| match fill {
                0 => (rng.next() % 256) as i32 - 128,
                1 => [-128, 127][idx & 1],
                2 => 127,
                _ => -128,
            })
            .collect()
    };
    let c_taps = y_taps + usize::from(pts[0]);
    (model.ar_coeffs_y, model.ar_coeffs_cb, model.ar_coeffs_cr) = (
        coeffs(pts[0], y_taps),
        coeffs(pts[1] || from_luma, c_taps),
        coeffs(pts[2] || from_luma, c_taps),
    );
    model
}

pub(super) fn film_grain_model() -> FilmGrainModel {
    let bytes =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf");
    let ParsedBitstream::Ivf(stream) = parse_bitstream_partial(bytes) else {
        panic!("film-grain fixture must be IVF");
    };
    let obu = stream.frames[0]
        .obus
        .iter()
        .find(|obu| obu.header.obu_type == ObuType::FilmGrain)
        .unwrap();
    let PayloadStatus::Parsed(ParsedObu::FilmGrain(grain)) = obu.payload_status().unwrap() else {
        panic!("film-grain fixture must contain a parsed model");
    };
    grain.models[0].model.clone()
}

fn plane<T: ReconSample>(width: usize, height: usize, samples: Vec<T>) -> Plane<T> {
    Plane::from_vec(
        PlaneSize::new(width, height).unwrap(),
        width,
        PlaneRect::new(0, 0, width, height).unwrap(),
        samples,
    )
    .unwrap()
}

fn frame_at_depth<T: ReconSample>(
    width: usize,
    height: usize,
    fmt: PixelFormat,
    depth: BitDepth,
    samples: &[u16],
) -> DecodedFrame<T> {
    let conv = |src: &[u16]| src.iter().map(|&x| T::try_from_u16(x).unwrap()).collect();
    let luma_size = PlaneSize::new(width, height).unwrap();
    let y_plane = plane(width, height, conv(&samples[..width * height]));
    let (u_plane, v_plane) = fmt
        .chroma_size(luma_size)
        .unwrap()
        .map_or((None, None), |cs| {
            let (w, h) = (cs.width(), cs.height());
            let chroma = |start: usize| Some(plane(w, h, conv(&samples[start..start + w * h])));
            (chroma(width * height), chroma(width * height + w * h))
        });
    let info = DecodedFrameInfo::new(
        OutputIndex::new(7),
        depth,
        fmt,
        luma_size,
        PlaneRect::new(0, 0, width, height).unwrap(),
    )
    .unwrap();
    crate::test_frame(info, FramePlanes::new(y_plane, u_plane, v_plane)).unwrap()
}

fn apply_film_grain<T: ReconSample>(
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    seed: u16,
) -> crate::Result<DecodedFrame<T>> {
    let spare = FramePlaneSamples::default();
    apply_film_grain_into_with(crate::test_backend(), frame, model, seed, spare)
}

fn output_samples<T: ReconSample>(frame: &DecodedFrame<T>) -> Vec<u16> {
    [Some(frame.y()), frame.u(), frame.v()]
        .into_iter()
        .flatten()
        .flat_map(Plane::visible_rows)
        .flatten()
        .copied()
        .map(ReconSample::to_u16)
        .collect()
}

fn scalar_lut(points: &[FilmGrainScalingPoint]) -> [i32; SCALING_LUT_LEN] {
    let mut lut = [points.first().map_or(0, |p| p.scaling as i32); SCALING_LUT_LEN];
    for (i, p) in points.iter().enumerate() {
        let start = p.value.min(255) as usize;
        let y = p.scaling as i32;
        let Some(next) = points.get(i + 1) else {
            lut[start..].fill(y);
            break;
        };
        let dx = next.value.min(255) as i32 - start as i32;
        if dx > 0 {
            let delta = (next.scaling as i32 - y) * ((65536 + (dx >> 1)) / dx);
            for x in 0..dx {
                lut[start + x as usize] = y + ((x * delta + 32768) >> 16);
            }
        }
    }
    lut
}

fn blend_weights(sub: usize, pos: usize) -> (i32, i32) {
    match (sub, pos) {
        (0, 0) => (27, 17),
        (0, _) => (17, 27),
        _ => (23, 22),
    }
}

fn reference_stripe(
    stripe: &mut Stripe,
    line: usize,
    geometry: &GrainGeometry,
    active: [bool; 3],
    grain: &ActiveFilmGrain<'_>,
    templates: &super::GrainTemplates,
) {
    let large = usize::from(grain.model.film_grain_block_size);
    let width = 16 << large;
    let line_seed = line * (width / 16);
    let mut reg = grain.grain_seed
        ^ ((((line_seed * 37 + 178) & 255) << 8) | ((line_seed * 173 + 105) & 255)) as u16;
    let mut clock = || {
        reg = (reg >> 1) | ((((reg & 0x100b).count_ones() & 1) as u16) << 15);
        usize::from(reg >> 7)
    };
    let mut offset = || {
        let val = clock();
        for _ in 0..3 {
            clock();
        }
        (val * (3 - large)) >> 6
    };
    let bound = 1 << (geometry.bit_depth - 1);
    for left in (0..geometry.widths[0]).step_by(width) {
        let (off_y, off_x) = (offset(), offset());
        for (pi, &enabled) in active[..stripe.plane_count].iter().enumerate() {
            if !enabled {
                continue;
            }
            let (sx, sy) = if pi == 0 {
                (0, 0)
            } else {
                (geometry.sub_x, geometry.sub_y)
            };
            let (src, pitch) = match pi {
                0 => (&templates.y, super::LUMA_GRAIN_WIDTH),
                1 => (&templates.cb, templates.chroma_width),
                _ => (&templates.cr, templates.chroma_width),
            };
            let (top, start) = (
                if sy == 0 { 9 + 2 * off_y } else { 6 + off_y },
                if sx == 0 { 9 + 2 * off_x } else { 6 + off_x },
            );
            let (stride, dst) = (stripe.widths[pi], stripe.plane_mut(pi));
            for row in 0..(width + 2) >> sy {
                for col in 0..(width + 2) >> sx {
                    let slot = &mut dst[row * stride + (left >> sx) + col];
                    let sample = src[(top + row) * pitch + start + col];
                    *slot = if grain.model.overlap_flag && left > 0 && col < 2 >> sx {
                        let (wo, wn) = blend_weights(sx, col);
                        round2(i32::from(*slot) * wo + i32::from(sample) * wn, 5)
                            .clamp(-bound, bound - 1) as i16
                    } else {
                        sample
                    };
                }
            }
        }
    }
}

fn reference_output<T: ReconSample>(
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    seed: u16,
) -> Vec<u16> {
    let grain = ActiveFilmGrain {
        model,
        grain_seed: seed,
    };
    let (bd, fmt) = (frame.bit_depth().bits(), frame.pixel_format());
    let (width, height) = (
        frame.y().visible_size().width(),
        frame.y().visible_size().height(),
    );
    let (sub_x, sub_y) = (
        usize::from(fmt.subsampling_x()),
        usize::from(fmt.subsampling_y()),
    );
    let geom = GrainGeometry {
        widths: plane_axis_lengths(width, sub_x),
        heights: plane_axis_lengths(height, sub_y),
        sub_x,
        sub_y,
        bit_depth: bd,
    };
    let num_planes = fmt.num_planes();
    let range = (-(1 << (bd - 1)), (1 << (bd - 1)) - 1);
    let templates = scalar_templates(&grain, sub_x, sub_y, bd, range);
    let luma_size = if model.film_grain_block_size { 32 } else { 16 };
    let mut stripes =
        [0, 1].map(|_| Stripe::new(&geom.widths[..num_planes], luma_size, sub_x, sub_y));
    let mut noise: Vec<Vec<Vec<i32>>> = vec![Vec::new(); num_planes];
    for line in 0..stripe_count(height, luma_size) {
        let cur = line & 1;
        reference_stripe(
            &mut stripes[cur],
            line,
            &geom,
            [true; 3],
            &grain,
            &templates,
        );
        for (pi, plane_noise) in noise.iter_mut().enumerate() {
            let sy = if pi > 0 { sub_y } else { 0 };
            let shift = 4 + usize::from(model.film_grain_block_size) - sy;
            let sw = stripes[cur].widths[pi];
            for r_idx in 0..1 << shift {
                if (line << shift) + r_idx >= geom.heights[pi] {
                    break;
                }
                let row = stripe_row_slice(stripes[cur].plane(pi), sw, r_idx, geom.widths[pi]);
                let old_row = r_idx + (luma_size >> sy);
                let blend = model.overlap_flag && line > 0 && r_idx < if sy == 0 { 2 } else { 1 };
                let (wo, wn) = blend_weights(sy, r_idx);
                plane_noise.push(
                    row.iter()
                        .enumerate()
                        .map(|(col, &s)| {
                            let s = i32::from(s);
                            if blend {
                                round2(
                                    i32::from(stripes[cur ^ 1].plane(pi)[old_row * sw + col]) * wo
                                        + s * wn,
                                    5,
                                )
                                .clamp(range.0, range.1)
                            } else {
                                s
                            }
                        })
                        .collect(),
                );
            }
        }
    }
    let (min_v, max_y, max_c) = output_ranges(&grain, bd);
    let sc_shift = model.grain_scaling_minus_8 + 8;
    let luts: Vec<_> = (0..num_planes)
        .map(|pi| scalar_lut(scaling_points_for_plane(model, pi)))
        .collect();
    let rows = |plane: &Plane<T>| -> Vec<Vec<i32>> {
        plane
            .visible_rows()
            .map(|row| row.iter().map(|s| i32::from(s.to_u16())).collect())
            .collect()
    };
    let luma = rows(frame.y());
    let mut planes = vec![luma.clone()];
    let mults = [
        (
            model.cb_luma_mult,
            model.cb_mult,
            model.cb_offset,
            model.num_cb_points,
        ),
        (
            model.cr_luma_mult,
            model.cr_mult,
            model.cr_offset,
            model.num_cr_points,
        ),
    ];
    for (idx, ch) in [frame.u(), frame.v()]
        .into_iter()
        .flatten()
        .enumerate()
        .take(num_planes - 1)
    {
        let (pi, (luma_mult, mult, off, pts)) = (idx + 1, mults[idx]);
        let mut out = rows(ch);
        if pts > 0 || model.chroma_scaling_from_luma {
            for (r_idx, row) in out.iter_mut().enumerate() {
                for (col, sample) in row.iter_mut().enumerate() {
                    let (lx, ly) = (col << sub_x, r_idx << sub_y);
                    let avg = if sub_x == 1 {
                        round2(luma[ly][lx] + luma[ly][(lx + 1).min(width - 1)], 1)
                    } else {
                        luma[ly][lx]
                    };
                    let orig = *sample;
                    let merged = if model.chroma_scaling_from_luma {
                        avg
                    } else {
                        (((avg * (i32::from(luma_mult.unwrap_or(128)) - 128)
                            + orig * (i32::from(mult.unwrap_or(128)) - 128))
                            >> 6)
                            + ((i32::from(off.unwrap_or(256)) - 256) << (bd - 8)))
                            .clamp(0, (1 << bd) - 1)
                    };
                    *sample = (orig
                        + round2(
                            scale_lut(&luts[pi], merged, bd) * noise[pi][r_idx][col],
                            sc_shift,
                        ))
                    .clamp(min_v, max_c);
                }
            }
        }
        planes.push(out);
    }
    if model.num_y_points > 0 {
        for (r_idx, row) in planes[0].iter_mut().enumerate() {
            for (col, sample) in row.iter_mut().enumerate() {
                *sample = (*sample
                    + round2(
                        scale_lut(&luts[0], *sample, bd) * noise[0][r_idx][col],
                        sc_shift,
                    ))
                .clamp(min_v, max_y);
            }
        }
    }
    planes
        .into_iter()
        .flatten()
        .flatten()
        .map(|s| s as u16)
        .collect()
}

fn check_stripe(
    (fmt, width, height): (PixelFormat, usize, usize),
    model: &FilmGrainModel,
    pattern: usize,
    rng: &mut TestRng,
) {
    fn check<T: ReconSample>(
        frame: &DecodedFrame<T>,
        model: &FilmGrainModel,
        seed: u16,
        want: &[u16],
    ) {
        for backend in crate::wide_kernels::test_support::host_backends() {
            let spare = FramePlaneSamples::default();
            let got = apply_film_grain_into_with(backend, frame, model, seed, spare).unwrap();
            assert_eq!(output_samples(&got), want, "grain seed {seed}");
        }
    }
    let seed = rng.next() as u16;
    let count = fmt
        .chroma_size(PlaneSize::new(width, height).unwrap())
        .unwrap()
        .map_or(width * height, |cs| {
            width * height + 2 * cs.width() * cs.height()
        });
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let max_val = depth.max_sample();
        let samples: Vec<_> = (0..count)
            .map(|i| match pattern {
                0 => 0,
                1 => max_val,
                2 => [0, max_val][i & 1],
                _ => (rng.next() % (u32::from(max_val) + 1)) as u16,
            })
            .collect();
        let wide = frame_at_depth::<u16>(width, height, fmt, depth, &samples);
        let want = reference_output(&wide, model, seed);
        check(&wide, model, seed, &want);
        if depth == BitDepth::Eight {
            let narrow = frame_at_depth::<u8>(width, height, fmt, depth, &samples);
            check(&narrow, model, seed, &want);
        }
    }
}

#[test]
fn short_grain_overlaps_match_scalar_and_preserve_guards() {
    use splot_core::simd::{SimdPolicy, resolve_backend};
    let mut rng = TestRng(0xa6c1_5f68_2843_f936);
    for bound in [128i16, 512] {
        let (lo, hi) = (-bound, bound - 1);
        for pattern in 0..5 {
            let mut noise = |phase: usize| {
                core::array::from_fn::<_, 16, _>(|i| match pattern {
                    0 => 0,
                    1 => lo,
                    2 => hi,
                    3 => [lo, hi][(i + phase) & 1],
                    _ => (rng.next() % (2 * bound) as u32) as i16 - bound,
                })
            };
            let (old, new) = (noise(0), noise(1));
            for len in 0..=16 {
                for [a, b] in [[27i16, 17], [17, 27], [23, 22]] {
                    let mut expected = [i16::MIN; 18];
                    for i in 0..len {
                        let sum =
                            i32::from(old[i]) * i32::from(a) + i32::from(new[i]) * i32::from(b);
                        expected[i + 1] = (((sum + 16) >> 5) as i16).clamp(lo, hi);
                    }
                    for policy in [SimdPolicy::Auto, SimdPolicy::Sse2, SimdPolicy::Avx2] {
                        let Ok(be) = resolve_backend(policy) else {
                            continue;
                        };
                        let mut out = [i16::MIN; 18];
                        let range = (i32::from(lo), i32::from(hi));
                        splot_core::with_simd!(be, simd => super::blend_noise_row(
                            simd, &mut out[1..], &old[..len], &new, [a, b], range,
                        ));
                        assert_eq!(out, expected);
                    }
                }
            }
        }
    }
}

#[test]
fn film_grain_matches_oracle_across_formats_depths_and_tables() {
    let (mut rng, base) = (TestRng(0x883a_71d2_04ce_b519), film_grain_model());
    for case in 0..16usize {
        let width = [1, 15, 31, 32, 33, 63, 64, 65][case % 8];
        let height = [1, 17, 33, 48][case % 4];
        let fmt = [
            PixelFormat::Yuv420,
            PixelFormat::Yuv422,
            PixelFormat::Yuv444,
            PixelFormat::Monochrome,
        ][case % 4];
        let mut model = base.clone();
        model.overlap_flag = case & 1 != 0;
        model.film_grain_block_size = case & 2 != 0;
        model.chroma_scaling_from_luma = case.is_multiple_of(3);
        model.clip_to_restricted_range = case.is_multiple_of(5);
        if case % 4 == 1 {
            model.point_y = [2, 3, 10, 19, 30, 254, 255]
                .into_iter()
                .enumerate()
                .map(|(i, x)| FilmGrainScalingPoint::new(x, 255 * (i as u32 & 1)))
                .collect();
            model.num_y_points = 7;
        } else if case % 4 == 3 {
            for pt in &mut model.point_y {
                pt.scaling = rng.next() % 256;
            }
        }
        check_stripe((fmt, width, height), &model, case % 4, &mut rng);
    }
    let samples: Vec<u16> = (0..64 * 48 * 3 / 2)
        .map(|idx| (idx * 19 % 256) as u16)
        .collect();
    let frame = frame_at_depth::<u8>(64, 48, PixelFormat::Yuv420, BitDepth::Eight, &samples);
    let first = apply_film_grain(&frame, &base, 42).unwrap();
    let ptr = first.y().samples().as_ptr();
    let second = apply_film_grain_into_with(
        crate::test_backend(),
        &frame,
        &base,
        42,
        first.into_plane_samples(),
    )
    .unwrap();
    assert_eq!(second.y().samples().as_ptr(), ptr);
    let lut = scalar_lut(&base.point_y);
    assert_eq!(scale_lut(&lut, 500, 8), lut[255]);
}

#[test]
fn film_grain_rejects_scaling_above_eight_bits() {
    let samples: Vec<u16> = (0..16 * 16 * 3).map(|idx| idx % 256).collect();
    let frame = frame_at_depth::<u8>(16, 16, PixelFormat::Yuv444, BitDepth::Eight, &samples);
    for (scaling, accepted) in [(255, true), (256, false), (u32::MAX, false)] {
        for plane in 0..3 {
            let mut model = film_grain_model();
            model.chroma_scaling_from_luma = false;
            let points = [&mut model.point_y, &mut model.point_cb, &mut model.point_cr];
            points.into_iter().nth(plane).unwrap()[0].scaling = scaling;
            let result = apply_film_grain(&frame, &model, 7);
            if accepted {
                assert_eq!(
                    output_samples(&result.unwrap()),
                    reference_output(&frame, &model, 7)
                );
            } else {
                assert!(matches!(
                    result,
                    Err(crate::ReconError::InvalidParameter { .. })
                ));
            }
        }
    }
}

#[test]
fn film_grain_large_stripe_matches_oracle() {
    let (mut rng, base) = (TestRng(0x5a17_9c31_d4e2_6b0f), film_grain_model());
    let pt = FilmGrainScalingPoint::new;
    let cases = [
        (PixelFormat::Yuv420, 513, 65, true, false, 0u8, 0usize),
        (PixelFormat::Yuv420, 513, 65, true, true, 1, 1),
        (PixelFormat::Yuv444, 128, 65, true, false, 2, 2),
        (PixelFormat::Yuv444, 129, 65, true, true, 0, 3),
        (PixelFormat::Yuv420, 513, 65, true, false, 0, 3),
        (PixelFormat::Yuv444, 129, 65, true, false, 1, 3),
        (PixelFormat::Yuv420, 513, 65, true, false, 1, 2),
        (PixelFormat::Yuv420, 513, 65, true, true, 2, 3),
        (PixelFormat::Yuv420, 256, 1, true, false, 0, 3),
        (PixelFormat::Yuv420, 129, 17, false, false, 0, 2),
        (PixelFormat::Yuv444, 128, 17, false, true, 1, 3),
        (PixelFormat::Yuv422, 257, 18, false, false, 0, 3),
    ];
    for (idx, &(fmt, width, height, block32, from_luma, table_kind, pattern)) in
        cases.iter().enumerate()
    {
        let mut model = base.clone();
        (model.overlap_flag, model.film_grain_block_size) = (true, block32);
        model.chroma_scaling_from_luma = from_luma;
        model.clip_to_restricted_range = idx & 1 != 0;
        let pts = match table_kind {
            0 => vec![pt(0, 0), pt(128, 255), pt(255, 12)],
            1 => vec![pt(0, 40), pt(255, 55)],
            _ => vec![pt(0, 96), pt(255, 96)],
        };
        let n = pts.len() as u8;
        (model.num_y_points, model.num_cb_points, model.num_cr_points) = (n, n, n);
        (model.point_y, model.point_cb, model.point_cr) = (pts.clone(), pts.clone(), pts);
        check_stripe((fmt, width, height), &model, pattern, &mut rng);
    }
}
