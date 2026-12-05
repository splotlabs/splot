// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::film_grain::FilmGrainModel;
use splot_core::obu::{ParsedObu, PayloadStatus};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;

use super::template::tests::scalar_templates;
use super::{
    ActiveFilmGrain, GrainBlock, GrainDestination, GrainGeometry, SCALING_LUT_LEN, Stripe,
    apply_film_grain, apply_film_grain_into_with, fill_stripe, init_scaling_lut, output_ranges,
    plane_axis_lengths, plane_from_visible, round2, scale_lut, scaling_points_for_plane,
    stripe_count, stripe_row_slice,
};
use crate::{
    BitDepth, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex, PixelFormat, Plane,
    PlaneRect, PlaneSize, ReconSample,
};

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
    let size = PlaneSize::new(width, height).unwrap();
    let rect = PlaneRect::new(0, 0, width, height).unwrap();
    Plane::from_vec(size, width, rect, samples).unwrap()
}

fn frame<T: ReconSample>(
    width: usize,
    height: usize,
    pixel_format: PixelFormat,
    samples: &[u8],
) -> DecodedFrame<T> {
    let samples = samples.iter().copied().map(u16::from).collect::<Vec<_>>();
    frame_at_depth(width, height, pixel_format, BitDepth::Eight, &samples)
}

fn frame_at_depth<T: ReconSample>(
    width: usize,
    height: usize,
    pixel_format: PixelFormat,
    bit_depth: BitDepth,
    samples: &[u16],
) -> DecodedFrame<T> {
    let convert = |values: &[u16]| {
        values
            .iter()
            .copied()
            .map(T::try_from_u16)
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
    };
    let luma_len = width * height;
    let luma = convert(&samples[..luma_len]);
    let luma_size = PlaneSize::new(width, height).unwrap();
    let chroma_size = pixel_format.chroma_size(luma_size).unwrap();
    let mut offset = luma_len;
    let (u, v) = if let Some(size) = chroma_size {
        let len = size.width() * size.height();
        let u = plane(
            size.width(),
            size.height(),
            convert(&samples[offset..offset + len]),
        );
        offset += len;
        let v = plane(
            size.width(),
            size.height(),
            convert(&samples[offset..offset + len]),
        );
        (Some(u), Some(v))
    } else {
        (None, None)
    };
    let rect = PlaneRect::new(0, 0, width, height).unwrap();
    let info = DecodedFrameInfo::new(
        OutputIndex::new(7),
        bit_depth,
        pixel_format,
        luma_size,
        rect,
    )
    .unwrap();
    DecodedFrame::try_new(info, FramePlanes::new(plane(width, height, luma), u, v)).unwrap()
}

fn sample_count(width: usize, height: usize, pixel_format: PixelFormat) -> usize {
    let luma = width * height;
    pixel_format
        .chroma_size(PlaneSize::new(width, height).unwrap())
        .unwrap()
        .map_or(luma, |size| luma + 2 * size.width() * size.height())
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

fn assert_u8_matches_u16_reference(
    width: usize,
    height: usize,
    pixel_format: PixelFormat,
    samples: &[u8],
    model: &FilmGrainModel,
    seed: u16,
) {
    let direct = apply_film_grain(
        &frame::<u8>(width, height, pixel_format, samples),
        model,
        seed,
    )
    .unwrap();
    let reference = apply_film_grain(
        &frame::<u16>(width, height, pixel_format, samples),
        model,
        seed,
    )
    .unwrap();
    assert_eq!(output_samples(&direct), output_samples(&reference));
}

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

#[test]
fn grain_into_a_retired_frame_reuses_its_storage_and_matches_a_new_buffer() {
    let model = film_grain_model();
    let samples = |step: usize| {
        (0..sample_count(40, 24, PixelFormat::Yuv420))
            .map(|index| (index * step) as u8)
            .collect::<Vec<_>>()
    };
    let first = frame::<u8>(40, 24, PixelFormat::Yuv420, &samples(37));
    let second = frame::<u8>(40, 24, PixelFormat::Yuv420, &samples(11));
    let retired = apply_film_grain(&first, &model, 0x1234).unwrap();
    let luma = retired.y().samples().as_ptr();

    let reused = apply_film_grain_into_with(
        crate::test_backend(),
        crate::KernelSelection::default(),
        &second,
        &model,
        0x4321,
        retired.into_plane_samples(),
    )
    .unwrap();

    assert_eq!(reused.y().samples().as_ptr(), luma);
    assert_eq!(reused, apply_film_grain(&second, &model, 0x4321).unwrap());
}

#[test]
fn fixed_seed_output_is_deterministic() {
    let model = film_grain_model();
    let samples = (0..sample_count(17, 19, PixelFormat::Yuv420))
        .map(|index| (index * 37) as u8)
        .collect::<Vec<_>>();
    let first = apply_film_grain(
        &frame::<u8>(17, 19, PixelFormat::Yuv420, &samples),
        &model,
        0x1234,
    )
    .unwrap();
    let second = apply_film_grain(
        &frame::<u8>(17, 19, PixelFormat::Yuv420, &samples),
        &model,
        0x1234,
    )
    .unwrap();
    let different_seed = apply_film_grain(
        &frame::<u8>(17, 19, PixelFormat::Yuv420, &samples),
        &model,
        0x4321,
    )
    .unwrap();

    assert_eq!(first, second);
    assert_ne!(output_samples(&first), output_samples(&different_seed));
}

#[test]
fn direct_u8_matches_u16_reference_across_randomized_small_planes() {
    let mut rng = TestRng(0x2f6e_2b1d_91c4_7a35);
    for case in 0..128 {
        let width = (rng.next() as usize % 17) + 1;
        let height = (rng.next() as usize % 17) + 1;
        let pixel_format = match case % 4 {
            0 => PixelFormat::Monochrome,
            1 => PixelFormat::Yuv420,
            2 => PixelFormat::Yuv422,
            _ => PixelFormat::Yuv444,
        };
        let mut model = film_grain_model();
        model.overlap_flag = case & 1 != 0;
        model.film_grain_block_size = case & 2 != 0;
        model.clip_to_restricted_range = case & 4 != 0;
        model.mc_identity = model.clip_to_restricted_range && case & 8 != 0;
        model.chroma_scaling_from_luma = case % 3 == 0;
        if model.chroma_scaling_from_luma {
            model.num_cb_points = 0;
            model.num_cr_points = 0;
        }
        let samples = (0..sample_count(width, height, pixel_format))
            .map(|_| rng.next() as u8)
            .collect::<Vec<_>>();
        assert_u8_matches_u16_reference(
            width,
            height,
            pixel_format,
            &samples,
            &model,
            rng.next() as u16,
        );
    }
}

#[test]
fn edge_dimensions_overlap_and_extreme_grain_values_match_reference() {
    let mut model = film_grain_model();
    model.overlap_flag = true;
    model.film_grain_block_size = true;
    for (index, coefficient) in model.ar_coeffs_y.iter_mut().enumerate() {
        *coefficient = if index & 1 == 0 { -128 } else { 127 };
    }
    for (index, coefficient) in model.ar_coeffs_cb.iter_mut().enumerate() {
        *coefficient = if index & 1 == 0 { 127 } else { -128 };
    }
    for (index, coefficient) in model.ar_coeffs_cr.iter_mut().enumerate() {
        *coefficient = if index & 1 == 0 { -128 } else { 127 };
    }
    for point in model
        .point_y
        .iter_mut()
        .chain(model.point_cb.iter_mut())
        .chain(model.point_cr.iter_mut())
    {
        point.scaling = 255;
    }

    for &(width, height) in &[(1, 1), (1, 33), (33, 1), (63, 65), (65, 63)] {
        let samples = (0..sample_count(width, height, PixelFormat::Yuv420))
            .map(|index| if index & 1 == 0 { 0 } else { 255 })
            .collect::<Vec<_>>();
        assert_u8_matches_u16_reference(
            width,
            height,
            PixelFormat::Yuv420,
            &samples,
            &model,
            0xffff,
        );
    }
}

/// Check full groups, row ends inside a group and short rows against the
/// scalar rule in AV2 § 7.21.7.5, including lane-order and signed products.
#[cfg(target_arch = "x86_64")]
#[test]
fn wide_noise_matches_scalar_at_both_depths() {
    use super::{NoiseParams, add_noise_row};
    use fearless_simd::{Level, Simd};

    fn check<S: Simd>(simd: S) {
        let mut rng = TestRng(0xc4e2_5871_3b70_d609);
        for depth in [8, 10] {
            let limit = 1_i16 << (depth - 1);
            let max_sample = (1_u16 << depth) - 1;
            for width in [1, 15, 31, 32, 33, 63, 64, 97] {
                for shift in 8..=11 {
                    let params = NoiseParams {
                        shift,
                        min: 16 << (depth - 8),
                        max: 235 << (depth - 8),
                        extra_bits: depth - 8,
                    };
                    let scale: Vec<i16> = (0..width)
                        .map(|lane| {
                            if lane % 3 == 0 {
                                255
                            } else {
                                (rng.next() % 256) as i16
                            }
                        })
                        .collect();
                    let noise: Vec<i16> = (0..width)
                        .map(|lane| match lane % 4 {
                            0 => -limit,
                            1 => limit - 1,
                            _ => (rng.next() % (2 * limit) as u32) as i16 - limit,
                        })
                        .collect();
                    let samples: Vec<u16> = (0..width)
                        .map(|lane| match lane % 4 {
                            0 => 0,
                            1 => max_sample,
                            _ => (rng.next() & u32::from(max_sample)) as u16,
                        })
                        .collect();
                    let expected: Vec<u16> = samples
                        .iter()
                        .zip(&scale)
                        .zip(&noise)
                        .map(|((&sample, &scale), &noise)| {
                            let delta = round2(i32::from(scale) * i32::from(noise), shift);
                            (i32::from(sample) + delta).clamp(params.min, params.max) as u16
                        })
                        .collect();
                    if depth == 8 {
                        let mut actual: Vec<u8> =
                            samples.iter().map(|&sample| sample as u8).collect();
                        add_noise_row::<_, _, true>(simd, &mut actual, &scale, &noise, params)
                            .unwrap();
                        assert!(
                            actual.iter().copied().map(u16::from).eq(expected),
                            "width {width}, shift {shift}, byte"
                        );
                    } else {
                        let mut actual = samples;
                        add_noise_row::<_, _, true>(simd, &mut actual, &scale, &noise, params)
                            .unwrap();
                        assert_eq!(actual, expected, "width {width}, shift {shift}, word");
                    }
                }
            }
        }
    }

    let level = Level::new();
    if let Some(avx2) = level.as_avx2() {
        check(avx2);
    }
    if let Some(avx512) = level.as_avx512() {
        avx512.vectorize(|| check(avx512));
    }
}

/// Run on one pinned core of an AVX-512 host. Each sample includes the
/// scoped row call, but excludes allocation, LUT lookup and grain synthesis.
#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "native AVX-512 timing"]
fn measure_wide_grain_noise_rows() {
    use super::{NoiseParams, add_noise_row};
    use fearless_simd::{Avx2, Avx512, Level, Simd};
    use std::{hint::black_box, time::Instant};

    const ITERATIONS: u32 = 16_384;
    fn measure<T: ReconSample>(
        initial: &[T],
        scale: &[i16],
        noise: &[i16],
        run: impl Fn(&mut [T], &[i16], &[i16]),
    ) -> f64 {
        let mut row = initial.to_vec(); // splot-copy-ok: each timed sample starts from the same pixels
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            run(black_box(&mut row), black_box(scale), black_box(noise));
        }
        black_box(row);
        start.elapsed().as_secs_f64() * 1.0e9 / f64::from(ITERATIONS)
    }

    fn bench<T: ReconSample>(depth: u8, avx2: Avx2, avx512: Avx512) {
        let max = (1_i32 << depth) - 1;
        let params = NoiseParams {
            shift: 8,
            min: 0,
            max,
            extra_bits: depth - 8,
        };
        let mut rng = TestRng(0x78db_cde2_44bf_12f5);
        let row: Vec<T> = (0..1920)
            .map(|_| T::try_from_u16((rng.next() & max as u32) as u16).unwrap())
            .collect();
        let scale: Vec<i16> = (0..row.len()).map(|_| (rng.next() % 256) as i16).collect();
        let noise: Vec<i16> = (0..row.len())
            .map(|_| (rng.next() & max as u32) as i16 - (1 << (depth - 1)))
            .collect();
        let narrow = || {
            measure(&row, &scale, &noise, |row, scale, noise| {
                add_noise_row::<_, _, false>(avx2, row, scale, noise, params).unwrap();
            })
        };
        let wide = || {
            measure(&row, &scale, &noise, |row, scale, noise| {
                avx512
                    .vectorize(
                        #[inline(always)]
                        || add_noise_row::<_, _, true>(avx512, row, scale, noise, params),
                    )
                    .unwrap();
            })
        };
        println!("depth,width,round,avx2_ns_per_row,avx512_ns_per_row");
        crate::wide_kernels::test_support::alternate(
            &format!("{depth},{}", row.len()),
            narrow,
            wide,
        );
    }

    let level = Level::new();
    let avx2 = level.as_avx2().expect("AVX2 required");
    let avx512 = level.as_avx512().expect("AVX-512 required");
    bench::<u8>(8, avx2, avx512);
    bench::<u16>(10, avx2, avx512);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn wide_luma_lookup_matches_the_exact_table() {
    use super::scale::{add_luma_noise_u8, add_luma_noise_u16};
    use super::{NoiseParams, round2, scale_lut};
    use fearless_simd::Simd;

    let Some(simd) = crate::wide_kernels::test_support::native_avx512() else {
        return;
    };
    let mut rng = TestRng(0x69c7_1941_9f31_5afa);
    let table: [u8; 256] = core::array::from_fn(|i| match i % 8 {
        0 => 0,
        1 => 255,
        _ => rng.next() as u8,
    });
    let coarse = core::array::from_fn(|i| i32::from(table[i.min(255)]));
    for width in [0, 1, 31, 32, 63, 64, 65, 127, 128, 255, 256, 257, 1920] {
        let initial8: Vec<u8> = (0..width).map(|i| i as u8).collect();
        let initial10: Vec<u16> = (0..width).map(|i| (i * 5) as u16 % 1024).collect();
        let noise8: Vec<i16> = (0..width)
            .map(|i| match i % 4 {
                0 => -128,
                1 => 127,
                _ => i16::from(rng.next() as u8) - 128,
            })
            .collect();
        let noise10: Vec<i16> = (0..width)
            .map(|i| match i % 4 {
                0 => -512,
                1 => 511,
                _ => (rng.next() % 1024) as i16 - 512,
            })
            .collect();
        for (min, max) in [(0, 255), (16, 235)] {
            for shift in 8..=11 {
                let params8 = NoiseParams {
                    shift,
                    min,
                    max,
                    extra_bits: 0,
                };
                let expected8: Vec<u8> = initial8
                    .iter()
                    .zip(&noise8)
                    .map(|(&sample, &n)| {
                        let s = scale_lut(&coarse, i32::from(sample), 8);
                        let delta = round2(s * i32::from(n), shift);
                        (i32::from(sample) + delta).clamp(min, max) as u8
                    })
                    .collect();
                let mut actual8 = initial8.clone();
                simd.vectorize(
                    #[inline(always)]
                    || add_luma_noise_u8::<_, true>(simd, &mut actual8, &table, &noise8, params8),
                )
                .unwrap();
                assert_eq!(
                    actual8, expected8,
                    "u8 width {width}, shift {shift}, range {min}..{max}"
                );

                let params10 = NoiseParams {
                    shift,
                    min: min << 2,
                    max: if max == 255 { 1023 } else { max << 2 },
                    extra_bits: 2,
                };
                let expected10: Vec<u16> = initial10
                    .iter()
                    .zip(&noise10)
                    .map(|(&sample, &n)| {
                        let s = scale_lut(&coarse, i32::from(sample), 10);
                        let delta = round2(s * i32::from(n), shift);
                        (i32::from(sample) + delta).clamp(params10.min, params10.max) as u16
                    })
                    .collect();
                let mut actual10 = initial10.clone();
                simd.vectorize(
                    #[inline(always)]
                    || {
                        add_luma_noise_u16::<_, true>(
                            simd,
                            &mut actual10,
                            &table,
                            &noise10,
                            params10,
                        )
                    },
                )
                .unwrap();
                assert_eq!(
                    actual10, expected10,
                    "u10 width {width}, shift {shift}, range {min}..{max}"
                );
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "native AVX-512 timing"]
fn measure_luma_grain_with_lookup() {
    use super::scale::{add_luma_noise_u8, luma_scale_row};
    use super::{NoiseParams, add_noise_row};
    use fearless_simd::{Level, Simd};
    use std::{hint::black_box, time::Instant};

    const WIDTH: usize = 1920;
    const ROWS: u32 = 16_384;
    let simd = Level::new().as_avx512().expect("AVX-512 required");
    let params = NoiseParams {
        shift: 8,
        min: 0,
        max: 255,
        extra_bits: 0,
    };
    let mut rng = TestRng(0x69c7_1941_9f31_5afa);
    let initial: [u8; WIDTH] = core::array::from_fn(|_| rng.next() as u8);
    let table: [u8; 256] = core::array::from_fn(|_| rng.next() as u8);
    let coarse = core::array::from_fn(|i| i32::from(table[i.min(255)]));
    let lut = super::ScaleLut::new(&coarse, 8);
    let noise: [i16; WIDTH] = core::array::from_fn(|_| i16::from(rng.next() as u8) - 128);
    let measure = |fused: bool| {
        let mut row = initial;
        let mut scale = [0; WIDTH];
        let start = Instant::now();
        for _ in 0..ROWS {
            let row = black_box(&mut row);
            let noise = black_box(&noise);
            let table = black_box(&table);
            if fused {
                simd.vectorize(
                    #[inline(always)]
                    || add_luma_noise_u8::<_, true>(simd, row, table, noise, params),
                )
                .unwrap();
            } else {
                simd.vectorize(
                    #[inline(always)]
                    || luma_scale_row(simd, &mut scale, row, black_box(&lut)),
                );
                let scale = black_box(&scale);
                simd.vectorize(
                    #[inline(always)]
                    || add_noise_row::<_, _, true>(simd, row, scale, noise, params),
                )
                .unwrap();
            }
        }
        black_box(row);
        start.elapsed().as_secs_f64() * 1.0e9 / f64::from(ROWS)
    };
    let _ = (measure(false), measure(true));
    println!("width,round,existing_ns_per_row,fused_ns_per_row");
    for round in 0..24 {
        let (base, fused) = if round % 2 == 0 {
            (measure(false), measure(true))
        } else {
            let fused = measure(true);
            (measure(false), fused)
        };
        println!("{WIDTH},{},{base:.2},{fused:.2}", round + 1);
    }
}

fn destination_allocation_is_retained<T: ReconSample + std::fmt::Debug + PartialEq>(
    samples: &[T],
) -> Vec<T> {
    let destination = GrainDestination {
        samples: crate::plane_buf::plane_buf_from(samples),
        stride: 2,
    };
    let pointer = destination.samples.as_ptr();
    let capacity = destination.samples.capacity();
    let plane = plane_from_visible(2, 2, destination).unwrap();
    let samples = plane.into_samples();

    assert_eq!(samples.as_ptr(), pointer);
    assert_eq!(samples.capacity(), capacity);
    samples.to_vec() // splot-copy-ok: the test compares against plain Vec storage
}

#[test]
fn u16_plane_retains_the_synthesis_allocation() {
    let mut samples = Vec::with_capacity(8);
    samples.extend([1_u16, 2, 3, 4]);
    assert_eq!(destination_allocation_is_retained(&samples), [1, 2, 3, 4]);
}

#[test]
fn u8_plane_uses_its_single_final_sample_allocation() {
    let mut samples = Vec::with_capacity(8);
    samples.extend([1_u8, 2, 3, 4]);
    assert_eq!(destination_allocation_is_retained(&samples), [1, 2, 3, 4]);
}

#[test]
fn scale_lut_maps_out_of_range_samples_to_the_last_entry() {
    let mut lut: [i32; 257] = core::array::from_fn(|index| index as i32 * 3);
    lut[256] = lut[255];
    assert_eq!(scale_lut(&lut, 1023, 10), lut[255]);
    assert_eq!(scale_lut(&lut, 4095, 10), lut[255]);
    assert_eq!(scale_lut(&lut, u16::MAX.into(), 10), lut[255]);
    assert_eq!(scale_lut(&lut, 6, 10), lut[1] + 2);
}

/// The § 7.21.7.5 process as written: the whole noise image first, then the
/// noise of every chroma sample from the source luma, then luma.
fn reference_output<T: ReconSample>(
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    seed: u16,
) -> Vec<u16> {
    let grain = ActiveFilmGrain {
        model,
        grain_seed: seed,
    };
    let bit_depth = frame.bit_depth().bits();
    let format = frame.pixel_format();
    let (width, height) = (
        frame.y().visible_size().width(),
        frame.y().visible_size().height(),
    );
    let (sub_x, sub_y) = (
        usize::from(format.subsampling_x()),
        usize::from(format.subsampling_y()),
    );
    let geometry = GrainGeometry {
        widths: plane_axis_lengths(width, sub_x),
        heights: plane_axis_lengths(height, sub_y),
        sub_x,
        sub_y,
        bit_depth,
    };
    let num_planes = format.num_planes();
    let range = (-(1 << (bit_depth - 1)), (1 << (bit_depth - 1)) - 1);
    let templates = scalar_templates(&grain, sub_x, sub_y, bit_depth, range);
    let luma_size = if model.film_grain_block_size { 32 } else { 16 };
    let mut stripes =
        [0, 1].map(|_| Stripe::new(&geometry.widths[..num_planes], luma_size, sub_x, sub_y));
    let mut noise: Vec<Vec<Vec<i32>>> = (0..num_planes).map(|_| Vec::new()).collect();
    for luma_num in 0..stripe_count(height, luma_size) {
        let current = luma_num & 1;
        splot_core::with_simd!(crate::test_backend(), simd => {
            fill_stripe(
                simd,
                &mut stripes[current],
                luma_num,
                &geometry,
                [true; 3],
                luma_size,
                &grain,
                &templates,
                range,
            );
        });
        for (plane, noise) in noise.iter_mut().enumerate() {
            let plane_sub_y = if plane > 0 { sub_y } else { 0 };
            let shift = 4 + usize::from(model.film_grain_block_size) - plane_sub_y;
            let stripe_width = stripes[current].widths[plane];
            for i in 0..1 << shift {
                if (luma_num << shift) + i >= geometry.heights[plane] {
                    break;
                }
                let row = stripe_row_slice(
                    &stripes[current].planes[plane],
                    stripe_width,
                    i,
                    geometry.widths[plane],
                );
                let old_row = i + (luma_size >> plane_sub_y);
                let blend =
                    model.overlap_flag && luma_num > 0 && i < if plane_sub_y == 0 { 2 } else { 1 };
                noise.push(
                    row.iter()
                        .enumerate()
                        .map(|(x, &g)| {
                            let g = i32::from(g);
                            if !blend {
                                return g;
                            }
                            let old = i32::from(
                                stripes[current ^ 1].planes[plane][old_row * stripe_width + x],
                            );
                            let (wo, wn) = match (plane_sub_y, i) {
                                (0, 0) => (27, 17),
                                (0, _) => (17, 27),
                                _ => (23, 22),
                            };
                            round2(old * wo + g * wn, 5).clamp(range.0, range.1)
                        })
                        .collect(),
                );
            }
        }
    }
    let (min_value, max_luma, max_chroma) = output_ranges(&grain, bit_depth);
    let scaling_shift = model.grain_scaling_minus_8 + 8;
    let luts: Vec<[i32; SCALING_LUT_LEN]> = (0..num_planes)
        .map(|plane| {
            let mut lut = [0; SCALING_LUT_LEN];
            init_scaling_lut(scaling_points_for_plane(model, plane), &mut lut);
            lut
        })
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
    for (index, chroma) in [frame.u(), frame.v()]
        .into_iter()
        .flatten()
        .enumerate()
        .take(num_planes - 1)
    {
        let plane = index + 1;
        let (luma_mult, mult, offset, points) = mults[index];
        let mut out = rows(chroma);
        if points > 0 || model.chroma_scaling_from_luma {
            for (y, row) in out.iter_mut().enumerate() {
                for (x, sample) in row.iter_mut().enumerate() {
                    let lx = x << sub_x;
                    let ly = y << sub_y;
                    let next = (lx + 1).min(width - 1);
                    let average = if sub_x == 1 {
                        round2(luma[ly][lx] + luma[ly][next], 1)
                    } else {
                        luma[ly][lx]
                    };
                    let orig = *sample;
                    let merged = if model.chroma_scaling_from_luma {
                        average
                    } else {
                        let combined = average * (i32::from(luma_mult.unwrap_or(128)) - 128)
                            + orig * (i32::from(mult.unwrap_or(128)) - 128);
                        ((combined >> 6)
                            + ((i32::from(offset.unwrap_or(256)) - 256) << (bit_depth - 8)))
                            .clamp(0, (1 << bit_depth) - 1)
                    };
                    let delta = round2(
                        scale_lut(&luts[plane], merged, bit_depth) * noise[plane][y][x],
                        scaling_shift,
                    );
                    *sample = (orig + delta).clamp(min_value, max_chroma);
                }
            }
        }
        planes.push(out);
    }
    if model.num_y_points > 0 {
        for (y, row) in planes[0].iter_mut().enumerate() {
            for (x, sample) in row.iter_mut().enumerate() {
                let delta = round2(
                    scale_lut(&luts[0], *sample, bit_depth) * noise[0][y][x],
                    scaling_shift,
                );
                *sample = (*sample + delta).clamp(min_value, max_luma);
            }
        }
    }
    planes
        .into_iter()
        .flatten()
        .flatten()
        .map(|sample| sample as u16)
        .collect()
}

/// [`GrainBlock::copy`] of `block` over `stripe`, one sample at a time.
fn scalar_block_copy(block: &GrainBlock<'_>, width: usize, stripe: &mut [i16]) {
    for row in 0..block.rows {
        let source = &block.template[block.source + row * block.template_width..][..width];
        let target = &mut stripe[block.target + row * block.stripe_width..][..width];
        for (col, (slot, &new)) in target.iter_mut().zip(source).enumerate() {
            *slot = match block.blend.get(col) {
                Some(&[old_weight, new_weight]) => {
                    let sum = i32::from(*slot) * i32::from(old_weight)
                        + i32::from(new) * i32::from(new_weight);
                    round2(sum, 5).clamp(block.range.0.into(), block.range.1.into()) as i16
                }
                None => new,
            };
        }
    }
}

#[test]
fn grain_block_copy_matches_the_scalar_overlap() {
    fn check<const WIDTH: usize>(rng: &mut TestRng, extreme: bool) {
        const BLENDS: [&[[i16; 2]]; 3] = [&[], &[[23, 22]], &[[27, 17], [17, 27]]];
        let (template_width, stripe_width, rows) = (WIDTH + 13, WIDTH + 7, 5);
        for (bits, blend) in [8u8, 10, 12]
            .into_iter()
            .flat_map(|bits| BLENDS.map(|blend| (bits, blend)))
        {
            let range = (-(1i16 << (bits - 1)), (1i16 << (bits - 1)) - 1);
            let mut sample = || match (extreme, rng.next() % 3) {
                (true, 0) => range.0,
                (true, 1) => range.1,
                _ => (rng.next() % (1 << bits)) as i16 + range.0,
            };
            let template: Vec<i16> = (0..template_width * rows + 3).map(|_| sample()).collect();
            let stripe: Vec<i16> = (0..stripe_width * rows + 2).map(|_| sample()).collect();
            let block = GrainBlock {
                template: &template,
                template_width,
                source: 3,
                stripe_width,
                target: 2,
                rows,
                blend,
                range,
            };
            let (mut actual, mut expected) = (stripe.clone(), stripe);
            splot_core::with_simd!(crate::test_backend(), simd => {
                block.copy::<_, WIDTH>(simd, &mut actual);
            });
            scalar_block_copy(&block, WIDTH, &mut expected);
            assert_eq!(
                actual, expected,
                "width {WIDTH}, {bits} bits, blend {blend:?}"
            );
        }
    }
    let mut rng = TestRng(0x7c15_9e37_79b9_4a2d);
    for extreme in [false, true] {
        check::<9>(&mut rng, extreme);
        check::<17>(&mut rng, extreme);
        check::<18>(&mut rng, extreme);
        check::<34>(&mut rng, extreme);
    }
}

#[test]
fn streamed_synthesis_matches_the_whole_noise_image_reference() {
    let mut rng = TestRng(0x51a7_e0c3_9b2d_4f61);
    for case in 0..96 {
        let width = (rng.next() as usize % 90) + 1;
        let height = (rng.next() as usize % 80) + 1;
        let pixel_format = match case % 4 {
            0 => PixelFormat::Yuv420,
            1 => PixelFormat::Yuv422,
            2 => PixelFormat::Yuv444,
            _ => PixelFormat::Monochrome,
        };
        let mut model = film_grain_model();
        model.overlap_flag = rng.next() & 1 != 0;
        model.film_grain_block_size = rng.next() & 1 != 0;
        model.clip_to_restricted_range = rng.next() & 1 != 0;
        model.mc_identity = model.clip_to_restricted_range && rng.next() & 1 != 0;
        model.chroma_scaling_from_luma = rng.next().is_multiple_of(3);
        model.grain_scaling_minus_8 = (rng.next() % 4) as u8;
        model.cb_mult = Some(rng.next() as u8);
        model.cb_luma_mult = Some(rng.next() as u8);
        model.cb_offset = Some((rng.next() % 512) as u16);
        model.cr_mult = Some(rng.next() as u8);
        model.cr_luma_mult = Some(rng.next() as u8);
        model.cr_offset = Some((rng.next() % 512) as u16);
        for point in model
            .point_y
            .iter_mut()
            .chain(&mut model.point_cb)
            .chain(&mut model.point_cr)
        {
            point.scaling = rng.next() % 256;
        }
        let seed = rng.next() as u16;
        let count = sample_count(width, height, pixel_format);
        let eight = (0..count)
            .map(|_| (rng.next() % 256) as u16)
            .collect::<Vec<_>>();
        let ten = (0..count)
            .map(|_| (rng.next() % 1024) as u16)
            .collect::<Vec<_>>();
        for (bit_depth, samples) in [(BitDepth::Eight, &eight), (BitDepth::Ten, &ten)] {
            let wide = frame_at_depth::<u16>(width, height, pixel_format, bit_depth, samples);
            let expected = reference_output(&wide, &model, seed);
            assert_eq!(
                output_samples(&apply_film_grain(&wide, &model, seed).unwrap()),
                expected,
                "case {case} {bit_depth:?}"
            );
            if bit_depth == BitDepth::Eight {
                let narrow = frame_at_depth::<u8>(width, height, pixel_format, bit_depth, samples);
                assert_eq!(
                    output_samples(&apply_film_grain(&narrow, &model, seed).unwrap()),
                    expected,
                    "case {case} u8"
                );
            }
        }
    }
}

use crate::kernel_timing;

mod rows;

#[test]
fn out_of_range_scaling_matches_the_whole_noise_image_reference() {
    let mut rng = TestRng(0x883a_71d2_04ce_b519);
    for case in 0..24 {
        let width = [1, 15, 63, 64, 65, 97][case % 6];
        let height = [1, 17, 33, 65][case % 4];
        let pixel_format = match case % 4 {
            0 => PixelFormat::Yuv420,
            1 => PixelFormat::Yuv422,
            2 => PixelFormat::Yuv444,
            _ => PixelFormat::Monochrome,
        };
        let mut model = film_grain_model();
        model.overlap_flag = case & 1 != 0;
        model.chroma_scaling_from_luma = case % 3 == 0;
        for (i, point) in model
            .point_y
            .iter_mut()
            .chain(&mut model.point_cb)
            .chain(&mut model.point_cr)
            .enumerate()
        {
            point.scaling = 256 + (rng.next() % 512) + (i as u32 * 37);
        }
        let seed = rng.next() as u16;
        let count = sample_count(width, height, pixel_format);
        let eight: Vec<u16> = (0..count).map(|_| (rng.next() % 256) as u16).collect();
        let ten: Vec<u16> = (0..count).map(|_| (rng.next() % 1024) as u16).collect();
        for (bit_depth, samples) in [(BitDepth::Eight, &eight), (BitDepth::Ten, &ten)] {
            let wide = frame_at_depth::<u16>(width, height, pixel_format, bit_depth, samples);
            let expected = reference_output(&wide, &model, seed);
            assert_eq!(
                output_samples(&apply_film_grain(&wide, &model, seed).unwrap()),
                expected,
                "out-of-range case {case} {bit_depth:?}"
            );
            if bit_depth == BitDepth::Eight {
                let narrow = frame_at_depth::<u8>(width, height, pixel_format, bit_depth, samples);
                assert_eq!(
                    output_samples(&apply_film_grain(&narrow, &model, seed).unwrap()),
                    expected,
                    "out-of-range case {case} u8"
                );
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
/// Alternating noise deltas exclude half-way products so the two signs round symmetrically.
fn kernel_timing_grain() {
    use super::scale::{add_luma_noise_row, luma_scale_row, scale_index_row};
    use super::{
        ChromaMix, NoiseParams, ScaleLut, add_noise_row, blend_noise_row, chroma_index_row,
        generate_grain,
    };
    use std::hint::black_box;

    fn run<S: fearless_simd::Simd, T: ReconSample>(simd: S, depth: u8, model: &FilmGrainModel) {
        let max = (1_i32 << depth) - 1;
        let extra_bits = depth - 8;
        let grain = ActiveFilmGrain {
            model,
            grain_seed: 3001,
        };
        let mut rng = TestRng(918_273);
        let row: Vec<_> = (0..1920)
            .map(|_| T::try_from_u16((rng.next() & max as u32) as u16).unwrap())
            .collect();
        let scale: Vec<_> = (0..row.len()).map(|_| (rng.next() % 256) as i16).collect();
        let noise: Vec<_> = (0..=row.len())
            .map(|_| (rng.next() & max as u32) as i16 - (1 << (depth - 1)))
            .collect();
        let lut = ScaleLut::from_points(scaling_points_for_plane(model, 0), depth);
        let natural_points = [
            (0, 86),
            (27, 86),
            (54, 90),
            (67, 98),
            (81, 102),
            (94, 105),
            (121, 108),
            (174, 106),
            (188, 96),
            (215, 73),
            (242, 64),
            (255, 64),
        ]
        .map(|(v, s)| splot_core::headers::film_grain::FilmGrainScalingPoint::new(v, s));
        let packed_lut = ScaleLut::from_points(&natural_points, depth);
        let mut indices = vec![0; row.len()];
        let luma = row.repeat(2);
        let mix = Some(ChromaMix {
            mult: 77,
            luma_mult: 23,
            offset: 3,
        });
        let params = NoiseParams {
            shift: 8,
            min: 0,
            max,
            extra_bits,
        };
        let range = (-(1 << (depth - 1)), (1 << (depth - 1)) - 1);
        let forward: Vec<_> = noise
            .iter()
            .zip(&scale)
            .map(|(&noise, &scale)| {
                let limit = (max / 2) as i16;
                let value = noise.clamp(-limit, limit);
                if (i32::from(value) * i32::from(scale)) & 255 == 128 {
                    value - value.signum()
                } else {
                    value
                }
            })
            .collect();
        let backward: Vec<_> = forward.iter().map(|&v| -v).collect();
        let noise_rows = [&forward, &backward];
        let mut model_coarse = [0_i32; SCALING_LUT_LEN];
        init_scaling_lut(scaling_points_for_plane(model, 0), &mut model_coarse);
        let mut natural_coarse = [0_i32; SCALING_LUT_LEN];
        init_scaling_lut(&natural_points, &mut natural_coarse);
        let reversible_pair =
            |coarse: &[i32; SCALING_LUT_LEN], samples: &[T]| -> (Vec<i16>, Vec<i16>) {
                let limit = (max / 2) as i16;
                let mut fwd = Vec::with_capacity(samples.len());
                let mut bwd = Vec::with_capacity(samples.len());
                for (&sample, &grain) in samples.iter().zip(&forward) {
                    let s0 = i32::from(sample.to_u16());
                    let sc0 = scale_lut(coarse, s0, depth);
                    let d0 = round2(sc0 * i32::from(grain), params.shift);
                    let s1 = (s0 + d0).clamp(params.min, params.max);
                    let step = s1 - s0;
                    let sc1 = scale_lut(coarse, s1, depth);
                    let found = (step != 0 && sc1 > 0)
                        .then(|| {
                            let est = -((step << params.shift) / sc1);
                            (est - 2..=est + 2)
                                .filter(|&c| c >= i32::from(-limit) && c <= i32::from(limit))
                                .find(|&c| round2(sc1 * c, params.shift) == -step)
                        })
                        .flatten();
                    if let Some(back) = found {
                        fwd.push(grain);
                        bwd.push(back as i16);
                    } else {
                        fwd.push(0);
                        bwd.push(0);
                    }
                }
                (fwd, bwd)
            };
        let (fused_fwd, fused_bwd) = reversible_pair(&model_coarse, &row);
        let (packed_fwd, packed_bwd) = reversible_pair(&natural_coarse, &row);
        let chroma_idx: Vec<i16> = (0..row.len())
            .map(|_| (rng.next() & max as u32) as i16)
            .collect();
        for width in [23_usize, 1919, 1920] {
            let label = |name| format!("recon/grain_{name}/{depth}bit/{width}");
            let chroma = width.div_ceil(2);
            kernel_timing::measure(&label("chroma_index_420"), || {
                chroma_index_row(
                    simd,
                    black_box(&mut indices[..chroma]),
                    &row[..chroma],
                    &row[..width],
                    1,
                    mix,
                    depth,
                )
                .unwrap();
            });
            kernel_timing::measure(&label("luma_scale"), || {
                luma_scale_row(
                    simd,
                    black_box(&mut indices[..width]),
                    black_box(&row[..width]),
                    &lut,
                );
            });
            kernel_timing::measure(&label("chroma_scale"), || {
                scale_index_row(
                    simd,
                    black_box(&mut indices[..chroma]),
                    black_box(&chroma_idx[..chroma]),
                    &lut,
                );
            });
            kernel_timing::measure(&label("chroma_index"), || {
                chroma_index_row(
                    simd,
                    black_box(&mut indices[..width]),
                    &row[..width],
                    &luma,
                    1,
                    mix,
                    depth,
                )
                .unwrap();
            });
            kernel_timing::measure(&label("overlap"), || {
                blend_noise_row(
                    simd,
                    black_box(&mut indices[..width]),
                    &noise[1..],
                    &noise,
                    [17, 27],
                    range,
                );
            });
            let mut noise_out: Vec<_> = row[..width]
                .iter()
                .zip(&scale)
                .zip(&forward)
                .map(|((&sample, &scale), &noise)| {
                    let delta = super::round2(i32::from(scale) * i32::from(noise), params.shift);
                    let value =
                        i32::from(sample.to_u16()).clamp((-delta).max(0), max - delta.max(0));
                    T::try_from_u16(value as u16).unwrap()
                })
                .collect();
            let mut phase = 0;
            kernel_timing::measure(&label("noise"), || {
                add_noise_row::<_, _, false>(
                    simd,
                    black_box(&mut noise_out),
                    &scale,
                    noise_rows[phase],
                    params,
                )
                .unwrap();
                phase ^= 1;
            });
            let mut fused_out = row[..width].to_vec(); // splot-copy-ok: isolated benchmark row
            let fused_noise = [&fused_fwd[..width], &fused_bwd[..width]];
            let mut fused_phase = 0;
            kernel_timing::measure(&label("luma_fused"), || {
                add_luma_noise_row(
                    simd,
                    black_box(&mut fused_out),
                    &lut,
                    fused_noise[fused_phase],
                    params,
                )
                .unwrap();
                fused_phase ^= 1;
            });
            if depth > 8 {
                kernel_timing::measure(&label("luma_scale_packed"), || {
                    luma_scale_row(
                        simd,
                        black_box(&mut indices[..width]),
                        black_box(&row[..width]),
                        &packed_lut,
                    );
                });
                let mut packed_out = row[..width].to_vec(); // splot-copy-ok: isolated benchmark row
                let packed_noise = [&packed_fwd[..width], &packed_bwd[..width]];
                let mut packed_phase = 0;
                kernel_timing::measure(&label("luma_fused_packed"), || {
                    add_luma_noise_row(
                        simd,
                        black_box(&mut packed_out),
                        &packed_lut,
                        packed_noise[packed_phase],
                        params,
                    )
                    .unwrap();
                    packed_phase ^= 1;
                });
            }
        }
        kernel_timing::measure(&format!("recon/grain_templates/{depth}bit/420"), || {
            black_box(generate_grain(simd, black_box(&grain), 1, 1, depth, range).unwrap());
        });
    }
    let model = film_grain_model();
    let backend = crate::kernel_backend::selected_backend().backend();
    splot_core::with_simd!(backend, simd => {
        run::<_, u8>(simd, 8, &model);
        run::<_, u16>(simd, 10, &model);
    });
}
