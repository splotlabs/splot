// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Film grain estimation against sources of known noise: the § 7.21.7
//! synthesis of each fitted model is measured like the source noise.

use super::*;
use crate::config::Config;
use splot_recon::{
    BitDepth, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex, Plane, PlaneRect,
    PlaneSize, apply_film_grain,
};

const WIDTH: usize = 128;
const HEIGHT: usize = 96;

/// A seeded Box-Muller Gaussian generator.
fn gaussian(seed: u32) -> impl FnMut() -> f64 {
    let mut state = seed | 1;
    let mut uniform = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (f64::from(state) + 1.0) / 4_294_967_297.0
    };
    move || (-2.0 * uniform().ln()).sqrt() * (2.0 * core::f64::consts::PI * uniform()).cos()
}

/// Unit-variance noise of `width x height` from the causal filter
/// `n = w + h * n[x - 1] + v * n[y - 1]`.
fn ar_noise(width: usize, height: usize, (h, v): (f64, f64), seed: u32) -> Vec<f64> {
    let mut next = gaussian(seed);
    let mut noise = vec![0.0; width * height];
    for y in 0..height {
        for x in 0..width {
            let left = if x > 0 { noise[y * width + x - 1] } else { 0.0 };
            let up = if y > 0 {
                noise[(y - 1) * width + x]
            } else {
                0.0
            };
            noise[y * width + x] = next() + h * left + v * up;
        }
    }
    let sigma = (noise.iter().map(|n| n * n).sum::<f64>() / noise.len() as f64).sqrt();
    noise.iter().map(|n| n / sigma).collect()
}

/// A source of `chroma` and `bit_depth` whose planes hold flat halves at 60
/// and 180 (8-bit scale) plus noise of filter `filter` and deviation
/// `sigma(plane, luma half)` 8-bit samples, with the clean planes.
fn noisy_frame(
    bit_depth: BitDepth,
    chroma: PixelFormat,
    filter: (f64, f64),
    sigma: impl Fn(usize, f64) -> f64,
) -> (SourceFrame, [Vec<u16>; 3]) {
    let mut config = Config::new(WIDTH as u32, HEIGHT as u32);
    config.bit_depth = bit_depth;
    config.chroma = chroma;
    let scale = f64::from(1u32 << (bit_depth.bits() - 8));
    let sizes = config.plane_sizes().unwrap_or_default();
    let mut clean: [Vec<u16>; 3] = Default::default();
    let mut noisy: [Vec<u16>; 3] = Default::default();
    for (plane, size) in sizes.iter().enumerate() {
        let (width, height) = (size.width(), size.height());
        let noise = ar_noise(width, height, filter, 0x2545_f491 + 2 * plane as u32);
        for (i, n) in noise.iter().enumerate() {
            let luma = if i % width < width / 2 { 60.0 } else { 180.0 };
            let base = if plane == 0 { luma } else { 128.0 };
            clean[plane].push((base * scale) as u16);
            noisy[plane].push(((base + sigma(plane, luma) * n) * scale).round() as u16);
        }
    }
    let frame =
        SourceFrame::new(&config, 0, noisy).unwrap_or_else(|_| unreachable!("valid planes"));
    (frame, clean)
}

/// `planes` of `chroma` and `bit_depth` with the grain of `model`.
fn grained(
    bit_depth: BitDepth,
    chroma: PixelFormat,
    planes: &[Vec<u16>; 3],
    model: &FilmGrainModel,
) -> [Vec<u16>; 3] {
    let size = PlaneSize::new(WIDTH, HEIGHT).unwrap();
    let rect = PlaneRect::new(0, 0, WIDTH, HEIGHT).unwrap();
    let plane = |index: usize| {
        let (w, h) = if index == 0 {
            (WIDTH, HEIGHT)
        } else {
            (
                WIDTH >> chroma.subsampling_x(),
                HEIGHT >> chroma.subsampling_y(),
            )
        };
        let size = PlaneSize::new(w, h).unwrap();
        Plane::from_vec(
            size,
            w,
            PlaneRect::new(0, 0, w, h).unwrap(),
            planes[index].clone(),
        )
        .unwrap()
    };
    let chroma_planes = (!chroma.is_monochrome()).then(|| (plane(1), plane(2)));
    let (u, v) = chroma_planes.map_or((None, None), |(u, v)| (Some(u), Some(v)));
    let info = DecodedFrameInfo::new(OutputIndex::new(0), bit_depth, chroma, size, rect).unwrap();
    let frame = DecodedFrame::try_new(info, FramePlanes::new(plane(0), u, v)).unwrap();
    crate::intra_frame::visible_planes(&apply_film_grain(&frame, model, 0x1234).unwrap()).unwrap()
}

/// The deviation and the horizontal lag-1 correlation of `noisy - clean`
/// over the samples of a plane of row length `width` whose column is in
/// `columns`, in 8-bit samples; the correlation skips the pairs across the
/// edges of the 16x16 luma grain blocks of § 7.21.7.5, which take their
/// noise from unrelated template positions.
fn measure(
    noisy: &[u16],
    clean: &[u16],
    (width, block): (usize, usize),
    columns: core::ops::Range<usize>,
    scale: f64,
) -> (f64, f64) {
    let noise: Vec<f64> = noisy
        .iter()
        .zip(clean)
        .map(|(&n, &c)| (f64::from(n) - f64::from(c)) / scale)
        .collect();
    let (mut energy, mut count, mut pairs, mut cross) = (0.0, 0.0, 0.0, 0.0);
    for (i, n) in noise.iter().enumerate() {
        let x = i % width;
        if columns.contains(&x) {
            energy += n * n;
            count += 1.0;
            if columns.contains(&(x + 1)) && (x + 1) % block != 0 {
                pairs += n * n;
                cross += n * noise[i + 1];
            }
        }
    }
    ((energy / count).sqrt(), cross / pairs)
}

/// White noise of 3 and 8 samples gives a lag-0 model whose synthesis has
/// the source deviation within 10% in both halves of every plane, at 8 and
/// 10 bits and in every subsampled format.
#[test]
fn white_noise_synthesizes_its_deviation() {
    for (bit_depth, chroma) in [
        (BitDepth::Eight, PixelFormat::Yuv420),
        (BitDepth::Ten, PixelFormat::Yuv420),
        (BitDepth::Eight, PixelFormat::Yuv422),
        (BitDepth::Ten, PixelFormat::Yuv444),
    ] {
        for sigma in [3.0, 8.0] {
            let (frame, clean) = noisy_frame(bit_depth, chroma, (0.0, 0.0), |_, _| sigma);
            let model = estimate(&frame, chroma, GrainModes::default())
                .unwrap()
                .unwrap();
            let name = format!("{bit_depth:?} {chroma:?} {sigma}");
            assert_eq!(model.ar_coeff_lag, 0, "{name}: {model:?}");
            let values: Vec<u32> = model.point_y.iter().map(|point| point.value).collect();
            assert!(
                values.len() == 2 && values[0].abs_diff(60) <= 1 && values[1].abs_diff(180) <= 1,
                "{name}: {values:?}"
            );
            let out = grained(bit_depth, chroma, &clean, &model);
            let scale = f64::from(1u32 << (bit_depth.bits() - 8));
            for plane in 0..3 {
                let width = WIDTH
                    >> if plane == 0 {
                        0
                    } else {
                        chroma.subsampling_x()
                    };
                for half in [0..width / 2, width / 2..width] {
                    let (measured, _) =
                        measure(&out[plane], &clean[plane], (width, 16), half.clone(), scale);
                    assert!(
                        (measured / sigma - 1.0).abs() < 0.1,
                        "{name} {plane} {half:?}: {measured}"
                    );
                }
            }
        }
    }
}

/// Noise of a lag-1 filter gives a model of lag 1 or more whose synthesis
/// has the source deviation within 10% and the source's horizontal lag-1
/// correlation within 0.1, in luma and in the chroma planes.
#[test]
fn correlated_noise_synthesizes_its_correlation() {
    for (bit_depth, chroma) in [
        (BitDepth::Eight, PixelFormat::Yuv420),
        (BitDepth::Ten, PixelFormat::Yuv444),
    ] {
        let (frame, clean) = noisy_frame(bit_depth, chroma, (0.5, 0.3), |_, _| 5.0);
        let model = estimate(&frame, chroma, GrainModes::default())
            .unwrap()
            .unwrap();
        let name = format!("{bit_depth:?} {chroma:?}");
        assert!(model.ar_coeff_lag >= 1, "{name}: {model:?}");
        let scale = f64::from(1u32 << (bit_depth.bits() - 8));
        let out = grained(bit_depth, chroma, &clean, &model);
        for plane in 0..3 {
            let sub = if plane == 0 {
                0
            } else {
                chroma.subsampling_x()
            };
            let (width, block) = (WIDTH >> sub, 16 >> sub);
            let (source_sigma, source_rho) = measure(
                frame.planes()[plane].as_slice(),
                &clean[plane],
                (width, block),
                0..width,
                scale,
            );
            let (sigma, rho) = measure(&out[plane], &clean[plane], (width, block), 0..width, scale);
            assert!(
                (sigma / source_sigma - 1.0).abs() < 0.1,
                "{name} {plane}: {sigma} vs {source_sigma}"
            );
            assert!(
                (rho - source_rho).abs() < 0.1,
                "{name} {plane}: {rho} vs {source_rho}"
            );
        }
    }
}

/// Chroma noise that follows the luma intensity gives a chroma index with a
/// luma weight, and the synthesis follows the luma halves within 15%.
#[test]
fn chroma_noise_that_follows_luma_indexes_by_luma() {
    let chroma = PixelFormat::Yuv444;
    let sigma = |plane: usize, luma: f64| match plane {
        0 => 4.0,
        _ => {
            if luma < 100.0 {
                2.0
            } else {
                6.0
            }
        }
    };
    let (frame, clean) = noisy_frame(BitDepth::Eight, chroma, (0.0, 0.0), sigma);
    let model = estimate(&frame, chroma, GrainModes::default())
        .unwrap()
        .unwrap();
    assert!(!model.chroma_scaling_from_luma);
    assert_ne!(model.cb_luma_mult, Some(128), "{model:?}");
    let out = grained(BitDepth::Eight, chroma, &clean, &model);
    for plane in 1..3 {
        for (half, expected) in [(0..WIDTH / 2, 2.0), (WIDTH / 2..WIDTH, 6.0)] {
            let (measured, _) = measure(&out[plane], &clean[plane], (WIDTH, 16), half, 1.0);
            assert!(
                (measured / expected - 1.0).abs() < 0.15,
                "{plane}: {measured} vs {expected}"
            );
        }
    }
}

/// The same noise in every plane of a 4:4:4 source takes the luma scaling
/// for chroma (`chroma_scaling_from_luma`), which codes no chroma points.
#[test]
fn equal_noise_takes_chroma_scaling_from_luma() {
    let (frame, _) = noisy_frame(
        BitDepth::Eight,
        PixelFormat::Yuv444,
        (0.0, 0.0),
        |_, luma| {
            if luma < 100.0 { 3.0 } else { 6.0 }
        },
    );
    let model = estimate(&frame, PixelFormat::Yuv444, GrainModes::default())
        .unwrap()
        .unwrap();
    assert!(model.chroma_scaling_from_luma, "{model:?}");
    assert!(model.point_cb.is_empty() && model.cb_mult.is_none());
    assert_eq!(model.ar_coeffs_cb.len(), 1);
}

/// Clean content, and noise under the threshold, give no grain.
#[test]
fn quiet_sources_get_no_grain() {
    for sigma in [0.0, 0.4] {
        let (frame, _) = noisy_frame(BitDepth::Eight, PixelFormat::Yuv420, (0.0, 0.0), |_, _| {
            sigma
        });
        assert!(
            estimate(&frame, PixelFormat::Yuv420, GrainModes::default())
                .unwrap()
                .is_none(),
            "{sigma}"
        );
    }
}

/// Noise in Cb alone gives Cr the single point `(128, 0)` in 4:2:0 (§ 6.17.10.2
/// pairs them) and no points in 4:2:2 and 4:4:4; Cb keeps its points, and
/// luma has none.
#[test]
fn chroma_420_pads_the_plane_without_points() {
    for chroma in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        for noisy in [1, 2] {
            let (frame, _) = noisy_frame(BitDepth::Eight, chroma, (0.0, 0.0), |plane, _| {
                if plane == noisy { 5.0 } else { 0.0 }
            });
            let model = estimate(&frame, chroma, GrainModes::default())
                .unwrap()
                .unwrap();
            let name = format!("{chroma:?} {noisy}");
            let (own, other) = if noisy == 1 {
                (&model.point_cb, &model.point_cr)
            } else {
                (&model.point_cr, &model.point_cb)
            };
            assert!(model.point_y.is_empty() && !own.is_empty(), "{name}");
            let padded: &[FilmGrainScalingPoint] = if chroma == PixelFormat::Yuv420 {
                &[FilmGrainScalingPoint::new(128, 0)]
            } else {
                &[]
            };
            assert_eq!(other.as_slice(), padded, "{name}");
            assert!(
                splot_core::headers::frame::encode_film_grain_obu(
                    splot_core::headers::sequence::ChromaFormatIdc::try_new(u32::from(
                        chroma.chroma_format_idc()
                    ))
                    .unwrap(),
                    &model,
                    splot_core::types::ExtendedLayerId::BASE,
                )
                .is_ok(),
                "{name}"
            );
        }
    }
}

/// More than 14 bins collapse to at most 14 points, and a straight line
/// keeps only its end points.
#[test]
fn reduce_keeps_at_most_14_points() {
    let wavy: Vec<(u8, f64)> = (0..16)
        .map(|i| (i * 16, if i % 2 == 0 { 10.0 } else { 90.0 }))
        .collect();
    assert_eq!(reduce(wavy).len(), MAX_FILM_GRAIN_POINTS);
    let line: Vec<(u8, f64)> = (0..16).map(|i| (i * 16, f64::from(i) * 4.0)).collect();
    let values: Vec<u32> = reduce(line).iter().map(|point| point.value).collect();
    assert_eq!(values, [0, 240]);
}

/// Strong edges and 2D texture across 85% of a frame do not inflate the
/// estimated noise: the flatness filter isolates the few flat blocks and
/// synthesizes their deviation within 15%.
#[test]
fn textured_frame_isolates_flat_noise() {
    let chroma = PixelFormat::Yuv420;
    let (mut frame, mut clean) = noisy_frame(BitDepth::Eight, chroma, (0.5, 0.3), |_, _| 3.0);
    let mut planes = frame.planes().clone();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let (bx, by) = (x / 16, y / 16);
            if bx < 2 && by < 4 {
                continue;
            }
            let texture = if (bx + by) % 2 == 0 {
                if (x % 4) < 2 { 50i32 } else { -50 }
            } else if ((x / 2) + (y / 2)) % 2 == 0 {
                40
            } else {
                -40
            };
            let idx = y * WIDTH + x;
            planes[0][idx] = (i32::from(planes[0][idx]) + texture).clamp(0, 255) as u16;
            clean[0][idx] = (i32::from(clean[0][idx]) + texture).clamp(0, 255) as u16;
        }
    }
    let mut config = Config::new(WIDTH as u32, HEIGHT as u32);
    config.chroma = chroma;
    frame = SourceFrame::new(&config, 0, planes).unwrap();
    let model = estimate(&frame, chroma, GrainModes::default())
        .unwrap()
        .unwrap();
    let out = grained(BitDepth::Eight, chroma, &clean, &model);
    let (measured, _) = measure(&out[0], &clean[0], (WIDTH, 16), 0..32, 1.0);
    assert!(
        (measured / 3.0 - 1.0).abs() < 0.15,
        "textured frame luma sigma {measured} vs 3.0: {model:?}"
    );
}

/// Constant chroma means fall back to a luma-only index fit, and high-mean
/// combinations stay within the coded offset range without collapsing to 255.
#[test]
fn chroma_index_handles_constant_chroma_and_high_offset() {
    let constant_chroma = [
        (60.0, 128.0, 2.0),
        (60.0, 128.0, 2.1),
        (180.0, 128.0, 6.0),
        (180.0, 128.0, 5.9),
    ];
    let idx = chroma_index(&constant_chroma);
    assert_ne!(idx.1, 128, "expected luma weight: {idx:?}");
    let lo = merged(idx, 60.0, 128.0);
    let hi = merged(idx, 180.0, 128.0);
    assert!(hi - lo > 100.0, "expected wide luma span: {lo}..{hi}");

    let high_means = [
        (150.0, 150.0, 3.0),
        (150.0, 170.0, 4.0),
        (170.0, 150.0, 4.0),
        (170.0, 170.0, 5.0),
    ];
    let idx = chroma_index(&high_means);
    let i_lo = merged(idx, 150.0, 150.0);
    let i_mid = merged(idx, 150.0, 170.0);
    let i_hi = merged(idx, 170.0, 170.0);
    assert!(
        i_lo >= 0.0 && i_lo < i_mid && i_mid < i_hi && i_hi <= 255.0,
        "expected distinct unclipped indices: {idx:?} -> {i_lo}, {i_mid}, {i_hi}"
    );
}

/// Zero-sigma blocks (such as clean borders) sharing an intensity cell with
/// noisy blocks do not collapse the cell limit to zero.
#[test]
fn mixed_zero_and_noisy_blocks_keep_noise() {
    let (frame, _) = noisy_frame(BitDepth::Eight, PixelFormat::Yuv420, (0.0, 0.0), |_, _| 4.0);
    let mut planes = frame.planes().clone();
    for y in 0..HEIGHT {
        for x in 0..32 {
            planes[0][y * WIDTH + x] = 60;
        }
    }
    let config = Config::new(WIDTH as u32, HEIGHT as u32);
    let mixed = SourceFrame::new(&config, 0, planes).unwrap();
    let model = estimate(&mixed, PixelFormat::Yuv420, GrainModes::default())
        .unwrap()
        .unwrap();
    assert!(!model.point_y.is_empty(), "{model:?}");
}

/// Correlated noise in one 4:2:0 chroma plane selects nonzero AR lag and gives
/// the padded other chroma plane a full-length zero AR tap vector.
#[test]
fn padded_420_chroma_with_nonzero_lag_codes_valid_ar() {
    let (frame, clean) = noisy_frame(
        BitDepth::Eight,
        PixelFormat::Yuv420,
        (0.5, 0.3),
        |plane, _| {
            if plane == 1 { 5.0 } else { 0.0 }
        },
    );
    let model = estimate(&frame, PixelFormat::Yuv420, GrainModes::default())
        .unwrap()
        .unwrap();
    assert!(model.ar_coeff_lag >= 1, "{model:?}");
    let lag = usize::from(model.ar_coeff_lag);
    let expected_taps = 2 * lag * (lag + 1);
    assert_eq!(model.ar_coeffs_cb.len(), expected_taps);
    assert_eq!(model.ar_coeffs_cr, vec![0; expected_taps]);
    assert!(
        splot_core::headers::frame::encode_film_grain_obu(
            splot_core::headers::sequence::ChromaFormatIdc::Yuv420,
            &model,
            splot_core::types::ExtendedLayerId::BASE,
        )
        .is_ok()
    );
    let _ = grained(BitDepth::Eight, PixelFormat::Yuv420, &clean, &model);
}

/// Clean 10-bit frames uniformly covered by coherent periodic texture (such as
/// alternating vertical stripes of amplitude 40 plus a 1-sample checkerboard,
/// or a pure 1-sample checkerboard) do not validate themselves as film grain.
#[test]
fn uniform_coherent_texture_gets_no_grain() {
    let mut config = Config::new(WIDTH as u32, HEIGHT as u32);
    config.bit_depth = BitDepth::Ten;
    config.chroma = PixelFormat::Yuv420;
    let sizes = config.plane_sizes().unwrap();
    let mid = 512i32;
    let make_frame = |pattern: fn(usize, usize) -> i32| {
        let planes = core::array::from_fn(|plane| {
            let size = sizes[plane];
            let (w, h) = (size.width(), size.height());
            let mut out = Vec::with_capacity(w * h);
            for y in 0..h {
                for x in 0..w {
                    let delta = if plane == 0 { pattern(x, y) } else { 0 };
                    out.push((mid + delta) as u16);
                }
            }
            out
        });
        SourceFrame::new(&config, 0, planes).unwrap()
    };
    let stripes_and_checker = make_frame(|x, y| {
        let stripe = if x % 2 == 0 { 40 } else { -40 };
        let checker = if (x + y) % 2 == 0 { 1 } else { -1 };
        stripe + checker
    });
    assert!(
        estimate(&stripes_and_checker, config.chroma, GrainModes::default())
            .unwrap()
            .is_none(),
        "uniform vertical stripes + 1-sample checkerboard must produce no grain"
    );
    let pure_checker = make_frame(|x, y| if (x + y) % 2 == 0 { 40 } else { -40 });
    assert!(
        estimate(&pure_checker, config.chroma, GrainModes::default())
            .unwrap()
            .is_none(),
        "uniform 1-sample checkerboard must produce no grain"
    );
}

/// [`Config::validate`] rejects non-default film-grain mode options when
/// `film_grain` is off, accepts them when `film_grain` is on, and
/// [`Config::first_pass_config`] resets both to defaults.
#[test]
fn config_validates_film_grain_mode_options() {
    let mut grain_size = Config::new(64, 64);
    grain_size.film_grain_block_size = FilmGrainBlockSize::Size32;
    assert!(matches!(
        grain_size.validate(),
        Err(Error::FilmGrainOptionWithoutFilmGrain {
            what: "film_grain_block_size"
        })
    ));
    let mut grain_overlap = Config::new(64, 64);
    grain_overlap.film_grain_overlap = true;
    assert!(matches!(
        grain_overlap.validate(),
        Err(Error::FilmGrainOptionWithoutFilmGrain {
            what: "film_grain_overlap"
        })
    ));
    grain_overlap.film_grain = true;
    grain_overlap.film_grain_block_size = FilmGrainBlockSize::Size32;
    assert!(grain_overlap.validate().is_ok());
    let first_pass = grain_overlap.first_pass_config().unwrap();
    assert!(!first_pass.film_grain);
    assert_eq!(first_pass.film_grain_block_size, FilmGrainBlockSize::Size16);
    assert!(!first_pass.film_grain_overlap);
    assert!(first_pass.validate().is_ok());
}

/// [`ContentDescription::film_grain_clipping`] enables restricted-range
/// clipping only when colour code points are declared without `full_range`,
/// and sets `fg_mc_identity` only when `matrix_coefficients` is `0` under
/// restricted range.
#[test]
fn content_description_derives_clip_and_mc_identity() {
    let mut content = crate::content::ContentDescription::default();
    assert_eq!(content.film_grain_clipping(), (false, false));
    content.timing_info = true;
    content.sample_aspect_ratio = Some((1, 1));
    assert_eq!(content.film_grain_clipping(), (false, false));
    content.color_primaries = 1;
    assert_eq!(content.film_grain_clipping(), (true, false));
    content.full_range = true;
    assert_eq!(content.film_grain_clipping(), (false, false));
    content.full_range = false;
    content.matrix_coefficients = crate::content::ContentDescription::MATRIX_IDENTITY;
    assert_eq!(content.film_grain_clipping(), (true, true));
    content.full_range = true;
    assert_eq!(content.film_grain_clipping(), (false, false));
}

/// Requested block size, overlap, restricted-range clipping and identity
/// matrix propagate into the model, and overlap calibration keeps the
/// synthesized deviation within 12% of the source for 16x16 and 32x32 blocks.
#[test]
fn grain_modes_calibrate_block_size_overlap_and_clipping() {
    for (block_size, overlap, clip, mc_identity) in [
        (FilmGrainBlockSize::Size16, false, false, false),
        (FilmGrainBlockSize::Size32, false, false, false),
        (FilmGrainBlockSize::Size16, true, false, false),
        (FilmGrainBlockSize::Size32, true, true, false),
        (FilmGrainBlockSize::Size32, true, true, true),
    ] {
        let modes = GrainModes {
            block_size,
            overlap,
            clip_to_restricted_range: clip,
            mc_identity,
        };
        let (frame, clean) =
            noisy_frame(BitDepth::Eight, PixelFormat::Yuv444, (0.0, 0.0), |_, _| 5.0);
        let model = estimate(&frame, PixelFormat::Yuv444, modes)
            .unwrap()
            .unwrap();
        assert_eq!(model.film_grain_block_size, block_size.is_32());
        assert_eq!(model.overlap_flag, overlap);
        assert_eq!(model.clip_to_restricted_range, clip);
        assert_eq!(model.mc_identity, clip && mc_identity);
        let out = grained(BitDepth::Eight, PixelFormat::Yuv444, &clean, &model);
        let (measured, _) = measure(&out[0], &clean[0], (WIDTH, 16), 0..WIDTH, 1.0);
        assert!(
            (measured / 5.0 - 1.0).abs() < 0.12,
            "{modes:?}: luma sigma {measured} vs 5.0"
        );
    }
}
