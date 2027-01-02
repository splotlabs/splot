// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Film grain estimation against sources of known noise: the § 7.21.7
//! synthesis of each fitted model is measured like the source noise.

use super::*;
use crate::config::Config;
use splot_recon::BitDepth;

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
    let frame = crate::test_support::decoded_frame(bit_depth, chroma, WIDTH, planes.clone());
    crate::frame::visible_planes(&apply_film_grain(&frame, model, 0x1234).unwrap())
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

fn fit_noise(frame: &SourceFrame, chroma: PixelFormat) -> FilmGrainModel {
    estimate(frame, chroma, GrainModes::default())
        .unwrap()
        .unwrap()
}

#[test]
fn signed_block_statistics_match_pixel_sums() {
    let mut rng = crate::test_support::Rng::new(0x51a7);
    for (w, h) in [(8, 8), (8, 16), (16, 16)] {
        let stride = w + 3;
        let len = (h - 1) * stride + w;
        let checker = (0..len).map(|i| 1023 * (i % 2) as u16).collect::<Vec<_>>();
        let random = (0..len).map(|_| rng.below(1024) as u16).collect();
        for pixels in [random, checker] {
            let src: Vec<u16> = pixels.iter().map(|v| 1023 - v).collect();
            let at = |i: usize| f64::from(pixels[i]);
            let d = |i: usize| f64::from(src[i]) - at(i);
            let second = |i, step| d(i - step) - 2.0 * d(i) + d(i + step);
            let each = |x: usize, y: usize| {
                (y..h - y).flat_map(move |r| (x..w - x).map(move |c| r * stride + c))
            };
            let (n, sum) = ((w * h) as f64, each(0, 0).map(d).sum::<f64>());
            let mean = sum / n;
            let energy: f64 = each(0, 0).map(|i| (d(i) - mean).powi(2)).sum();
            let moment = |side: usize| n * (side * side - 1) as f64 / 12.0;
            let center = |v: usize, side: usize| v as f64 - (side - 1) as f64 * 0.5;
            let sx = each(0, 0)
                .map(|i| at(i) * center(i % stride, w))
                .sum::<f64>();
            let sy = each(0, 0)
                .map(|i| at(i) * center(i / stride, h))
                .sum::<f64>();
            let dh = |i| second(i, 1);
            let lap = |i| dh(i - stride) - 2.0 * dh(i) + dh(i + stride);
            let power =
                |x, y, d: &dyn Fn(usize) -> f64| each(x, y).map(|i| d(i).powi(2)).sum::<f64>();
            let rms = |x, y, d: &dyn Fn(usize) -> f64| {
                (power(x, y, d) / (6 * each(x, y).count()) as f64).sqrt()
            };
            let got = crate::kernels::encode_simd!(simd => block_stats(simd, &pixels, Some(&src), stride, (w, h)));
            assert_eq!(got.mean, each(0, 0).map(at).sum::<f64>() / n);
            assert_eq!(got.slope, [sx / moment(w), sy / moment(h)]);
            assert_eq!(got.noise_mean, mean);
            assert_eq!(got.noise_energy, energy);
            assert_eq!(
                got.lap,
                (power(1, 1, &lap) / ((w - 2) * (h - 2)) as f64).sqrt() / 6.0
            );
            assert_eq!(
                got.aniso,
                (rms(1, 0, &dh) / rms(0, 1, &|i| second(i, stride))).ln()
            );
        }
    }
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
            let model = fit_noise(&frame, chroma);
            let name = format!("{bit_depth:?} {chroma:?} {sigma}");
            assert_eq!(model.ar_coeff_lag, 0, "{name}: {model:?}");
            let values: Vec<u32> = model.point_y.iter().map(|point| point.value).collect();
            assert!(
                values.len() == 2 && values[0].abs_diff(60) <= 1 && values[1].abs_diff(180) <= 1,
                "{name}: {values:?}"
            );
            let out = grained(bit_depth, chroma, &clean, &model);
            let scale = f64::from(1u32 << (bit_depth.bits() - 8));
            let uv = chroma.subsampling_x();
            for (plane, sub) in [0, uv, uv].into_iter().enumerate() {
                let width = WIDTH >> sub;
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
        let model = fit_noise(&frame, chroma);
        let name = format!("{bit_depth:?} {chroma:?}");
        assert!(model.ar_coeff_lag >= 1, "{name}: {model:?}");
        let scale = f64::from(1u32 << (bit_depth.bits() - 8));
        let out = grained(bit_depth, chroma, &clean, &model);
        let uv = chroma.subsampling_x();
        for (plane, sub) in [0, uv, uv].into_iter().enumerate() {
            let (width, block) = (WIDTH >> sub, 16 >> sub);
            let (source_sigma, source_rho) = measure(
                frame.samples()[plane].as_slice(),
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
    let model = fit_noise(&frame, chroma);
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
    let model = fit_noise(&frame, PixelFormat::Yuv444);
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
            let model = fit_noise(&frame, chroma);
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
                crate::headers::encode_film_grain_obu(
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
    let mut planes = frame.samples();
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
    let model = fit_noise(&frame, chroma);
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
    let mut planes = frame.samples();
    for y in 0..HEIGHT {
        for x in 0..32 {
            planes[0][y * WIDTH + x] = 60;
        }
    }
    let config = Config::new(WIDTH as u32, HEIGHT as u32);
    let mixed = SourceFrame::new(&config, 0, planes).unwrap();
    let model = fit_noise(&mixed, PixelFormat::Yuv420);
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
    let model = fit_noise(&frame, PixelFormat::Yuv420);
    assert!(model.ar_coeff_lag >= 1, "{model:?}");
    let lag = usize::from(model.ar_coeff_lag);
    let expected_taps = 2 * lag * (lag + 1);
    assert_eq!(model.ar_coeffs_cb.len(), expected_taps);
    assert_eq!(model.ar_coeffs_cr, vec![0; expected_taps]);
    assert!(
        crate::headers::encode_film_grain_obu(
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
    assert!(!first_pass.film_grain_update);
    assert!(first_pass.validate().is_ok());

    let mut grain_update = Config::new(64, 64);
    grain_update.film_grain_update = true;
    assert!(matches!(
        grain_update.validate(),
        Err(Error::FilmGrainOptionWithoutFilmGrain {
            what: "film_grain_update"
        })
    ));
    grain_update.film_grain = true;
    assert!(grain_update.validate().is_ok());
    let first_pass = grain_update.first_pass_config().unwrap();
    assert!(!first_pass.film_grain_update);
    assert!(first_pass.validate().is_ok());
    grain_update.single_picture = true;
    assert!(matches!(
        grain_update.validate(),
        Err(Error::SinglePictureWith { .. })
    ));

    let mut denoise_cfg = Config::new(64, 64);
    denoise_cfg.denoise_noise_level = Config::MAX_DENOISE_NOISE_LEVEL + 1;
    assert!(matches!(
        denoise_cfg.validate(),
        Err(Error::InvalidDenoiseNoiseLevel { level: 51 })
    ));
    denoise_cfg.denoise_noise_level = 20;
    denoise_cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 0 };
    assert!(matches!(
        denoise_cfg.validate(),
        Err(Error::LosslessWith { ref what }) if what == "denoise_noise_level"
    ));
    denoise_cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 80 };
    denoise_cfg.film_grain_block_size = FilmGrainBlockSize::Size32;
    denoise_cfg.film_grain_overlap = true;
    denoise_cfg.film_grain_update = true;
    assert!(denoise_cfg.validate().is_ok());
    let first_pass = denoise_cfg.first_pass_config().unwrap();
    assert_eq!(first_pass.denoise_noise_level, 0);
    assert!(!first_pass.film_grain);
    assert!(!first_pass.film_grain_overlap);
    assert!(!first_pass.film_grain_update);
    assert!(first_pass.validate().is_ok());
    denoise_cfg.denoise_noise_level = Config::MAX_DENOISE_NOISE_LEVEL;
    assert!(denoise_cfg.validate().is_ok());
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
            fast_calibration: false,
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

/// Helper building a luma-only [`FilmGrainModel`] with constant scaling `scale`
/// and lag-1 luma AR coefficients `ar`.
fn test_slot_model(scale: u32, ar: [i32; 4]) -> FilmGrainModel {
    let mut model = FilmGrainModel {
        num_y_points: 2,
        point_y: vec![
            FilmGrainScalingPoint::new(16, scale),
            FilmGrainScalingPoint::new(240, scale),
        ],
        ..Default::default()
    };
    if ar != [0; 4] {
        model.ar_coeff_lag = 1;
        model.ar_coeffs_y = ar.to_vec();
    }
    model
}

/// [`slots::model_distance`] normalizes scaling shifts and AR lags across
/// models, accepts small perturbations under the thresholds, and rejects mode
/// or plane mismatches and larger changes.
#[test]
fn slot_model_distance_handles_shifts_lags_and_thresholds() {
    let base = test_slot_model(80, [16, 0, 8, 0]);
    assert_eq!(slots::model_distance(&base, &base), Some(0.0));

    let mut shifted = base.clone();
    shifted.grain_scaling_minus_8 = 1;
    shifted.point_y = vec![
        FilmGrainScalingPoint::new(16, 160),
        FilmGrainScalingPoint::new(240, 160),
    ];
    assert_eq!(slots::model_distance(&base, &shifted), Some(0.0));

    let near_scale = test_slot_model(88, [16, 0, 8, 0]);
    assert!(slots::model_distance(&base, &near_scale).is_some());
    let far_scale = test_slot_model(100, [16, 0, 8, 0]);
    assert!(slots::model_distance(&base, &far_scale).is_none());

    let near_ar = test_slot_model(80, [18, 0, 8, 0]);
    assert!(slots::model_distance(&base, &near_ar).is_some());
    let far_ar = test_slot_model(80, [32, 0, 8, 0]);
    assert!(slots::model_distance(&base, &far_ar).is_none());

    let mut lag2 = base.clone();
    lag2.ar_coeff_lag = 2;
    lag2.ar_coeffs_y = vec![0; 12];
    let set1 = ar::tap_set(1, false);
    let set2 = ar::tap_set(2, false);
    for (idx, &coeff) in set1.iter().zip(&base.ar_coeffs_y) {
        let pos = set2.iter().position(|x| x == idx).unwrap();
        lag2.ar_coeffs_y[pos] = coeff;
    }
    assert_eq!(slots::model_distance(&base, &lag2), Some(0.0));

    let mut overlap = base.clone();
    overlap.overlap_flag = true;
    assert!(slots::model_distance(&base, &overlap).is_none());
}

/// [`slots::GrainSlotTable`] allocates slots `0..=7`, reuses matching slots
/// with empty OBU output, evicts the least-recently-used eligible slot after 8
/// distinct models, enforces temporal-layer and leading-frame availability, and
/// clears on RAP reset.
#[test]
fn slot_table_reuses_evicts_lru_and_enforces_layer_and_leading_rules() {
    use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};

    let mut table = slots::GrainSlotTable::default();
    let chroma = ChromaFormatIdc::Yuv420;
    let base_l = (
        ExtendedLayerId::BASE,
        EmbeddedLayerId::BASE,
        TemporalLayerId::BASE,
    );
    let t2 = (
        ExtendedLayerId::BASE,
        EmbeddedLayerId::BASE,
        TemporalLayerId::from_bits(2),
    );

    let scales = [16u32, 24, 34, 48, 66, 90, 124, 170];
    for (expected, &scale) in scales.iter().enumerate() {
        let (slot, obu) = table
            .select(test_slot_model(scale, [0; 4]), chroma, base_l, false)
            .unwrap();
        assert_eq!(slot, expected as u8);
        assert!(!obu.is_empty());
    }
    let (reused, obu) = table
        .select(test_slot_model(scales[0], [0; 4]), chroma, base_l, false)
        .unwrap();
    assert_eq!(reused, 0);
    assert!(obu.is_empty());

    let (evicted, obu) = table
        .select(test_slot_model(235, [0; 4]), chroma, base_l, false)
        .unwrap();
    assert_eq!(evicted, 1, "slot 0 was just used, so slot 1 is LRU");
    assert!(!obu.is_empty());

    table.reset();
    let (s0, obu0) = table
        .select(test_slot_model(20, [0; 4]), chroma, base_l, false)
        .unwrap();
    assert_eq!(s0, 0);
    assert!(!obu0.is_empty());

    let (s1, obu1) = table
        .select(test_slot_model(80, [0; 4]), chroma, t2, false)
        .unwrap();
    assert_eq!(s1, 1);
    assert!(!obu1.is_empty());

    let (s2, obu2) = table
        .select(test_slot_model(80, [0; 4]), chroma, base_l, false)
        .unwrap();
    assert_eq!(s2, 2, "tlayer 0 must not reuse a slot defined on tlayer 2");
    assert!(!obu2.is_empty());

    let (s0_reused, obu_empty) = table
        .select(test_slot_model(20, [0; 4]), chroma, t2, false)
        .unwrap();
    assert_eq!(
        s0_reused, 0,
        "tlayer 2 can reuse a slot defined on tlayer 0"
    );
    assert!(obu_empty.is_empty());

    let (s3, obu3) = table
        .select(test_slot_model(160, [0; 4]), chroma, base_l, true)
        .unwrap();
    assert_eq!(s3, 3);
    assert!(!obu3.is_empty());
    let (s4, obu4) = table
        .select(test_slot_model(160, [0; 4]), chroma, base_l, false)
        .unwrap();
    assert_eq!(s4, 4, "regular frame must not reuse a leading-frame slot");
    assert!(!obu4.is_empty());
}

#[test]
fn denoise_residual_fit_matches_source_noise_and_rejects_clean_texture() {
    fn synth<T: ReconSample>(
        cfg: &Config,
        planes: [(&[T], usize); 3],
        model: &FilmGrainModel,
    ) -> Vec<u16> {
        let df = crate::test_support::decoded_frame(
            cfg.bit_depth,
            cfg.chroma,
            planes[0].1,
            planes.map(|(p, _)| p.to_vec()),
        );
        let grained = apply_film_grain(&df, model, 0x1357).unwrap();
        let [y, _, _] = crate::frame::visible_planes(&grained);
        y.into_iter().map(ReconSample::to_u16).collect()
    }

    let modes = GrainModes::default();
    for (chroma, bit_depth, correlated) in [
        (PixelFormat::Monochrome, BitDepth::Eight, false),
        (PixelFormat::Yuv420, BitDepth::Eight, false),
        (PixelFormat::Yuv420, BitDepth::Eight, true),
        (PixelFormat::Yuv422, BitDepth::Ten, false),
        (PixelFormat::Yuv444, BitDepth::Ten, true),
    ] {
        let mut cfg = Config::new(256, 256);
        cfg.chroma = chroma;
        cfg.bit_depth = bit_depth;
        let shift = bit_depth.bits() - 8;
        let scale = f64::from(1u32 << shift);
        let max = i32::from(bit_depth.max_sample());
        let sizes = cfg.plane_sizes().unwrap();
        let mut state = 0x7a2b_419du32;
        let planes = core::array::from_fn(|p| {
            let Some(size) = sizes.get(p) else {
                return Vec::new();
            };
            let (w, h) = (size.width(), size.height());
            let mut raw = vec![0.0f64; w * h];
            for sample in &mut raw {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *sample = ((state % 15) as i32 - 7) as f64 * scale;
            }
            if correlated {
                let mut filt = vec![0.0f64; w * h];
                for i in 0..w * h {
                    let left = if i % w > 0 { filt[i - 1] } else { 0.0 };
                    let up = if i >= w { filt[i - w] } else { 0.0 };
                    filt[i] = raw[i] + 0.50 * left + 0.25 * up;
                }
                raw = filt.into_iter().map(|v| 0.7 * v).collect();
            }
            let mut out = Vec::with_capacity(w * h);
            for y in 0..h {
                let base = if y < h / 2 { 80i32 } else { 176i32 } << shift;
                let gain = if y < h / 2 { 1.0 } else { 1.4 };
                for x in 0..w {
                    let n = (raw[y * w + x] * gain).round() as i32;
                    out.push((base + n).clamp(0, max) as u16);
                }
            }
            out
        });
        let noisy = SourceFrame::new(&cfg, 0, planes).unwrap();
        let denoised = denoise::denoised_frame(&noisy, 20);
        let input = GrainInput::new(&denoised, Some(&noisy));
        let model = estimate_with_original(crate::test_simd_backend(), input, chroma, modes)
            .unwrap()
            .expect("noisy residual must produce a film grain model");
        assert!(model.num_y_points > 0, "{chroma:?} {bit_depth:?}");
        if correlated {
            assert!(
                model.ar_coeff_lag >= 1,
                "{chroma:?} {bit_depth:?}: expected AR lag >= 1 for correlated residual"
            );
        }
        let synth_y = match denoised.planes() {
            SourcePlanes::Eight(p) => synth(&cfg, p, &model),
            SourcePlanes::Ten(p) => synth(&cfg, p, &model),
        };
        let samples = denoised.samples();
        let std_dev = |ys: &[u16]| {
            let power: f64 = ys
                .iter()
                .zip(&samples[0])
                .map(|(&s, &d)| (f64::from(s) - f64::from(d)).powi(2))
                .sum();
            (power / ys.len() as f64).sqrt()
        };
        let std_removed = std_dev(&noisy.samples()[0]);
        let std_added = std_dev(&synth_y);
        let rel_err = (std_added - std_removed).abs() / std_removed.max(1e-6);
        assert!(
            rel_err < 0.25,
            "{chroma:?} {bit_depth:?} corr={correlated}: synthesized std {std_added:.2} vs removed {std_removed:.2} (rel {rel_err:.2})"
        );
    }

    let cfg = Config::new(128, 96);
    let sizes = cfg.plane_sizes().unwrap();
    let planes = core::array::from_fn(|p| {
        let s = sizes[p];
        let (w, h) = (s.width(), s.height());
        let mut buf = vec![128u16; w * h];
        for y in 0..h {
            for x in 0..w {
                if x < w / 3 && y < h / 2 {
                    buf[y * w + x] = if (x / 2 + y / 2) % 2 == 0 { 40 } else { 210 };
                } else {
                    buf[y * w + x] = 100 + ((x + y) / 4) as u16;
                }
            }
        }
        buf
    });
    let clean_textured = SourceFrame::new(&cfg, 0, planes).unwrap();
    let denoised = denoise::denoised_frame(&clean_textured, 20);
    let model = estimate_with_original(
        crate::test_simd_backend(),
        GrainInput::new(&denoised, Some(&clean_textured)),
        cfg.chroma,
        modes,
    )
    .unwrap();
    assert!(
        model.is_none(),
        "clean textured frame should not produce a film grain model: {model:?}"
    );
}

/// Pure axis-aligned ramps (`gx2 > 0, gy2 == 0` or vice versa) are flagged
/// as strongly anisotropic so `denoised_flat_mask` excludes directional edges,
/// while truly flat blocks (`gx2 == 0 && gy2 == 0`) keep zero anisotropy.
#[test]
fn denoised_flat_mask_rejects_axis_aligned_edges_and_keeps_flat_blocks() {
    let flat_block = vec![128u8; 16 * 16];
    assert_eq!(denoised_edge_stats(&flat_block, 16, (16, 16)), (0.0, 0.0));

    let vert_edge: Vec<u8> = (0..16 * 16).map(|i| ((i % 16) * 10) as u8).collect();
    let (sobel_v, aniso_v) = denoised_edge_stats(&vert_edge, 16, (16, 16));
    assert!(sobel_v > 0.0 && aniso_v > MAX_NOISE_ANISO);

    let horiz_edge: Vec<u8> = (0..16 * 16).map(|i| ((i / 16) * 10) as u8).collect();
    let (sobel_h, aniso_h) = denoised_edge_stats(&horiz_edge, 16, (16, 16));
    assert!(sobel_h > 0.0 && aniso_h > MAX_NOISE_ANISO);

    let mut stats = vec![(0.8, 0.0, 0.0); MIN_BLOCKS + 2];
    stats.push((0.8, sobel_v, aniso_v));
    stats.push((0.8, sobel_h, aniso_h));
    let mask = denoised_flat_mask(&stats, 1.0);
    assert!(mask[..MIN_BLOCKS + 2].iter().all(|&keep| keep));
    assert_eq!(mask[MIN_BLOCKS + 2..], [false, false]);
}

#[test]
fn ar_stability_and_chroma_luma_calibration_are_accurate() {
    let mut stable = vec![0.0, 0.3, 0.0, 0.5];
    let orig = stable.clone();
    ar::stabilize_taps(&mut stable, 1);
    assert_eq!(stable, orig);

    let mut separable = vec![-0.49, 0.7, 0.0, 0.7];
    let orig_sep = separable.clone();
    ar::stabilize_taps(&mut separable, 1);
    assert_eq!(separable, orig_sep);

    let mut unstable = vec![0.0, 0.65, 0.0, 0.65];
    ar::stabilize_taps(&mut unstable, 1);
    assert!(
        unstable.iter().map(|v| v.abs()).sum::<f64>() < 1.0,
        "unstable filter was not damped: {unstable:?}"
    );

    for (bit_depth, fast) in [
        (BitDepth::Eight, false),
        (BitDepth::Eight, true),
        (BitDepth::Ten, true),
    ] {
        let mut cfg = Config::new(WIDTH as u32, HEIGHT as u32);
        cfg.bit_depth = bit_depth;
        cfg.chroma = PixelFormat::Yuv444;
        let scale = f64::from(1u32 << (bit_depth.bits() - 8));
        let max = i32::from(bit_depth.max_sample());
        let y_n = ar_noise(WIDTH, HEIGHT, (0.0, 0.0), 0x3141_5927);
        let u_n = ar_noise(WIDTH, HEIGHT, (0.0, 0.0), 0x2718_2819);
        let v_n = ar_noise(WIDTH, HEIGHT, (0.0, 0.0), 0x1618_0339);
        let y: Vec<u16> = y_n
            .iter()
            .map(|&n| {
                ((128.0 + 5.0 * n) * scale)
                    .round()
                    .clamp(0.0, f64::from(max)) as u16
            })
            .collect();
        let make_c = |w: &[f64]| {
            y_n.iter()
                .zip(w)
                .map(|(&yn, &wn)| {
                    let cn = 0.6 * yn + 0.8 * wn;
                    ((128.0 + 5.0 * cn) * scale)
                        .round()
                        .clamp(0.0, f64::from(max)) as u16
                })
                .collect::<Vec<_>>()
        };
        let frame = SourceFrame::new(&cfg, 0, [y, make_c(&u_n), make_c(&v_n)]).unwrap();
        let modes = GrainModes {
            fast_calibration: fast,
            ..GrainModes::default()
        };
        let model = estimate(&frame, PixelFormat::Yuv444, modes)
            .unwrap()
            .unwrap();
        let mid = 128u16 << (bit_depth.bits() - 8);
        let clean = [
            vec![mid; WIDTH * HEIGHT],
            vec![mid; WIDTH * HEIGHT],
            vec![mid; WIDTH * HEIGHT],
        ];
        let out = grained(bit_depth, PixelFormat::Yuv444, &clean, &model);
        let (mut xy, mut xx, mut yy) = (0.0f64, 0.0f64, 0.0f64);
        for (&sy, &sc) in out[0].iter().zip(&out[1]) {
            let dy = f64::from(sy) - f64::from(mid);
            let dc = f64::from(sc) - f64::from(mid);
            xy += dy * dc;
            xx += dy * dy;
            yy += dc * dc;
        }
        let synth_corr = xy / (xx * yy).sqrt();
        assert!(
            (synth_corr - 0.6).abs() < 0.12,
            "{bit_depth:?} fast={fast}: expected synth chroma-luma corr ~0.6, got {synth_corr:.3} ({model:?})"
        );
    }
}

#[test]
fn robust_bin_noise_and_chroma_index_reject_outliers() {
    let mut blocks: Vec<(f64, f64)> = (0..10).map(|_| (120.0, 4.0)).collect();
    blocks.push((120.0, 18.0));
    blocks.push((120.0, 0.0));
    let bins = bin_noise(blocks.into_iter());
    assert_eq!(bins.len(), 1);
    assert!(
        (bins[0].1 - 4.0).abs() < 0.15,
        "outlier inflated bin_noise: {bins:?}"
    );

    let mut chroma_blocks: Vec<(f64, f64, f64)> = (0..12)
        .map(|i| {
            let luma = if i < 6 { 60.0 } else { 180.0 };
            let chroma = 120.0 + f64::from((i % 3) * 8);
            let sigma = if i < 6 { 2.0 } else { 6.0 };
            (luma, chroma, sigma)
        })
        .collect();
    chroma_blocks.push((60.0, 128.0, 22.0));
    let idx = chroma_index(&chroma_blocks);
    assert_ne!(
        idx.1, 128,
        "outlier broke luma-driven chroma_index: {idx:?}"
    );
}

#[test]
fn slot_hysteresis_and_mild_drift_blending_prevent_popping() {
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::film_grain::parse_film_grain;
    use splot_core::span::ByteOffset;
    use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};

    let mut table = slots::GrainSlotTable::default();
    let chroma = ChromaFormatIdc::Yuv420;
    let base_l = (
        ExtendedLayerId::BASE,
        EmbeddedLayerId::BASE,
        TemporalLayerId::BASE,
    );
    let (s0, obu0) = table
        .select(test_slot_model(80, [16, 0, 8, 0]), chroma, base_l, false)
        .unwrap();
    assert_eq!(s0, 0);
    assert!(!obu0.is_empty());

    let (s1, obu1) = table
        .select(test_slot_model(100, [16, 0, 8, 0]), chroma, base_l, false)
        .unwrap();
    assert_eq!(s1, 1);
    assert!(!obu1.is_empty());
    let parsed_obus = parse_annex_b_obus_partial(&obu1);
    assert!(parsed_obus.error.is_none() && parsed_obus.obus.len() == 1);
    let fg = parse_film_grain(&mut BitReader::new(
        parsed_obus.obus[0].payload,
        ByteOffset::new(0),
    ))
    .unwrap();
    let blended = &fg.models[0].model;
    let eff = f64::from(blended.point_y[0].scaling)
        / f64::from(1u32 << u32::from(blended.grain_scaling_minus_8));
    assert!(
        (eff - 94.0).abs() <= 1.0,
        "expected mild transition blend ~94, got {eff}"
    );

    let (reused, obu_empty) = table
        .select(test_slot_model(86, [16, 0, 8, 0]), chroma, base_l, false)
        .unwrap();
    assert_eq!(reused, 1, "hysteresis should keep active slot 1");
    assert!(obu_empty.is_empty());
}
