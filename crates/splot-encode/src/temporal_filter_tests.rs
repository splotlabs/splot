// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Mutex;

use splot_parallel::ThreadCount;
use splot_recon::{BitDepth, PixelFormat};

use super::*;
use crate::config::Config;
use crate::rate_control::FrameType;

/// A smooth texture panned right by `pan` luma samples per frame, with
/// uniform noise of up to `amplitude` 8-bit steps from `seed` (more in V
/// than in U, more in U than in Y).
fn frame(config: &Config, index: u32, pan: f64, amplitude: u32, seed: u32) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let scale = 1 << (config.bit_depth.bits() - 8);
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (sx, sy) = match plane {
            0 => (0, 0),
            _ => (config.chroma.subsampling_x(), config.chroma.subsampling_y()),
        };
        let spread = amplitude * (2 + plane as u32) / 2;
        (0..size.width() * size.height())
            .map(|i| {
                let x = ((i % size.width()) << sx) as f64 - pan * f64::from(index);
                let y = ((i / size.width()) << sy) as f64;
                let v = 120.0
                    + 50.0 * (0.21 * x + 0.05 * y + plane as f64).sin()
                    + 40.0 * (0.13 * y - 0.04 * x).cos()
                    + 25.0 * (0.0011 * x * y).sin();
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = if spread == 0 {
                    0.0
                } else {
                    f64::from(state % (2 * spread + 1)) - f64::from(spread)
                };
                ((v + noise).clamp(0.0, 255.0) * f64::from(scale)).round() as u16
            })
            .collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// The quantization noise of these tests, in 1/16: steps of about 28.
const NOISE: u32 = 1000;

/// A plan of `display` as a hidden base frame or a key frame.
fn plan(display: u64, frame_type: FrameType) -> GopFrame {
    GopFrame {
        frame_index: display,
        display_index: display,
        frame_type,
        order_hint: display as u32,
        show_frame: frame_type == FrameType::Key,
        layer: 0,
        refresh_frame_flags: 1,
        ref_slots: 1,
        explicit_map: false,
        primary_slot: None,
        opens_temporal_unit: true,
        closes_temporal_unit: frame_type == FrameType::Key,
        intra_only: false,
        implicit_output: false,
        open_loop: false,
        leading: false,
        switch: None,
        tlayer: splot_core::types::TemporalLayerId::BASE,
        mlayer: splot_core::types::EmbeddedLayerId::BASE,
        scene: (0..u64::MAX).into(),
        hint_slots: 0,
    }
}

/// A clip of `count` frames analysed by a lookahead on `pool`.
struct Clip {
    frames: Vec<SourceFrame>,
    lookahead: Lookahead,
}

fn clip(
    config: &Config,
    count: u32,
    make: impl Fn(u32) -> SourceFrame,
    pool: Option<WorkerPool>,
) -> Clip {
    let mut lookahead = Lookahead::new(config, config.preset.params(), pool);
    let frames: Vec<SourceFrame> = (0..count).map(make).collect();
    for (index, frame) in frames.iter().enumerate() {
        lookahead.push(frame, index as u64);
    }
    Clip { frames, lookahead }
}

impl Clip {
    fn filter(
        &self,
        plan: &GopFrame,
        noise: u32,
        frames: u8,
        pool: Option<&WorkerPool>,
    ) -> Option<SourceFrame> {
        let sources = |display: u64| self.frames.get(usize::try_from(display).ok()?);
        filter_frame(
            &self.lookahead,
            &sources,
            plan,
            noise,
            [(frames, 100); 2],
            subsampling(&self.frames[0]),
            pool,
        )
    }
}

fn subsampling(frame: &SourceFrame) -> [u8; 2] {
    let sizes = frame.plane_sizes();
    match sizes.get(1) {
        Some(chroma) => [
            u8::from(chroma.width() < sizes[0].width()),
            u8::from(chroma.height() < sizes[0].height()),
        ],
        None => [1, 1],
    }
}

fn mse(a: &[u16], b: &[u16]) -> f64 {
    let sum: f64 = a
        .iter()
        .zip(b)
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    sum / a.len() as f64
}

/// A still and three panning noisy clips, in every chroma format and both
/// bit depths, with blocks cut by the frame edges: the filtered base frame
/// is much closer to the noise-free frame than its source in every plane
/// under a quantizer coarser than the noise, so the vectors follow the
/// motion. A quantizer finer than the noise keeps the noise.
#[test]
fn filtering_removes_noise_along_the_motion() {
    for (pan, bit_depth, chroma) in [
        (0.0, BitDepth::Eight, PixelFormat::Yuv420),
        (4.0, BitDepth::Ten, PixelFormat::Yuv422),
        (3.0, BitDepth::Eight, PixelFormat::Yuv444),
        (6.0, BitDepth::Eight, PixelFormat::Monochrome),
    ] {
        let mut config = Config::new(136, 72);
        config.bit_depth = bit_depth;
        config.chroma = chroma;
        let noisy = clip(&config, 5, |i| frame(&config, i, pan, 12, i + 1), None);
        let filtered = |noise| noisy.filter(&plan(2, FrameType::Inter), noise, 2, None);
        let fine = filtered(NOISE / 50).unwrap();
        assert_eq!(fine.planes(), noisy.frames[2].planes(), "{pan} {chroma:?}");
        let filtered = filtered(20 * NOISE).unwrap();
        let clean = frame(&config, 2, pan, 0, 0);
        for plane in 0..config.plane_sizes().unwrap().len() {
            let before = mse(&noisy.frames[2].samples()[plane], &clean.samples()[plane]);
            let after = mse(&filtered.samples()[plane], &clean.samples()[plane]);
            assert!(
                after < 0.5 * before,
                "{pan} {chroma:?} plane {plane}: {after} vs {before}"
            );
        }
        assert_eq!(filtered.plane_sizes(), noisy.frames[2].plane_sizes());
    }
}

#[test]
fn a_color_cut_at_constant_luma_keeps_the_key_frame_colors() {
    let config = Config::new(64, 64);
    let make = |i| {
        let u = if i == 0 { 64 } else { 192 };
        let planes = [vec![128; 4096], vec![u; 1024], vec![256 - u; 1024]];
        SourceFrame::new(&config, u64::from(i), planes).unwrap()
    };
    let cut = clip(&config, 2, make, None);
    let key = plan(0, FrameType::Key);
    let filtered = cut.filter(&key, NOISE, 1, None).unwrap();
    assert_eq!(filtered.planes(), cut.frames[0].planes());
}

/// Chroma does not follow a neighbour that luma refuses, although its own
/// error is small.
#[test]
fn chroma_follows_luma_across_a_brightness_cut() {
    let config = Config::new(64, 64);
    let make = |i: u32| {
        let i = i as u16;
        let planes = [
            vec![60 + 120 * i; 4096],
            vec![100 + 4 * i; 1024],
            vec![90; 1024],
        ];
        SourceFrame::new(&config, u64::from(i), planes).unwrap()
    };
    let cut = clip(&config, 2, make, None);
    let filtered = cut.filter(&plan(0, FrameType::Key), NOISE, 1, None);
    assert!(filtered.is_none_or(|filtered| filtered.planes() == cut.frames[0].planes()));
}

/// The filter reads the nearest frames first, both sides of a base frame
/// and only later frames of a key frame, up to the ends of the clip.
#[test]
fn neighbours_follow_the_frame_kind() {
    let config = Config::new(96, 64);
    let noisy = clip(&config, 7, |i| frame(&config, i, 2.0, 12, i + 3), None);
    for (kind, display, read) in [
        (FrameType::Inter, 3, vec![3, 4, 2, 5, 1, 6, 0]),
        (FrameType::Key, 3, vec![3, 4, 5, 6]),
        (FrameType::Inter, 6, vec![6, 7, 5, 4, 3]),
    ] {
        let seen = Mutex::new(Vec::new());
        let sources = |display: u64| {
            seen.lock().unwrap().push(display);
            noisy.frames.get(usize::try_from(display).ok()?)
        };
        filter_frame(
            &noisy.lookahead,
            &sources,
            &plan(display, kind),
            NOISE,
            [(3, 100); 2],
            [1, 1],
            None,
        );
        assert_eq!(*seen.lock().unwrap(), read, "{kind:?} {display}");
    }
}

/// Shown inter frames and upper-layer frames are not filtered, nor is any
/// frame when the frame count or the strength is zero.
#[test]
fn only_key_and_hidden_base_frames_are_filtered() {
    let config = Config::new(64, 64);
    let noisy = clip(&config, 3, |i| frame(&config, i, 0.0, 12, i + 5), None);
    let shown = GopFrame {
        show_frame: true,
        ..plan(1, FrameType::Inter)
    };
    let upper = GopFrame {
        layer: 1,
        ..plan(1, FrameType::Inter)
    };
    assert!(noisy.filter(&shown, NOISE, 1, None).is_none());
    assert!(noisy.filter(&upper, NOISE, 1, None).is_none());
    assert!(
        noisy
            .filter(&plan(1, FrameType::Inter), NOISE, 0, None)
            .is_none()
    );
    let sources = |display: u64| noisy.frames.get(display as usize);
    let base = plan(1, FrameType::Inter);
    assert!(
        filter_frame(
            &noisy.lookahead,
            &sources,
            &base,
            NOISE,
            [(1, 100), (1, 0)],
            [1, 1],
            None
        )
        .is_none()
    );
    assert!(noisy.filter(&base, NOISE, 1, None).is_some());
    assert!(
        noisy
            .filter(&plan(0, FrameType::Key), NOISE, 1, None)
            .is_some()
    );
}

/// Weights follow the RD-calibrated Wiener response at both bit depths and
/// drop to zero far beyond the noise threshold.
#[test]
fn weights_follow_the_share_of_the_noise() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let weighting = Weighting {
            noise: 32,
            source_noise: 0,
            full: MAX_WEIGHT / 2,
            bit_depth,
            grain_boost: false,
        };
        let weight =
            |mse: u64| weighting.block_weight((mse * 64) << (2 * (bit_depth.bits() - 8)), 64);
        assert_eq!(
            [weight(0), weight(2), weight(200)],
            [512, 128, 0],
            "{bit_depth:?}"
        );
        let spatial =
            |mse: u64| weighting.spatial_weight((mse * 64) << (2 * (bit_depth.bits() - 8)), 64);
        assert_eq!([spatial(0), spatial(2), spatial(200)], [512, 128, 0]);
    }
    assert_eq!(wiener_q10(0, 64), MAX_WEIGHT);
    assert_eq!(wiener_q10(64, 64), MAX_WEIGHT / 2);
    assert_eq!(wiener_q10(64 * 32, 64), 0);
}

/// The parabola through the errors at -1, 0 and 1 sample finds the minimum
/// of a quadratic in eighths of a sample, stays within a sample and ignores
/// flat and concave errors.
#[test]
fn the_vertex_is_the_minimum_of_a_quadratic() {
    for eighths in -7..=7 {
        let error = |x: i64| ((8 * x - eighths) * (8 * x - eighths) * 5 + 40) as u64;
        assert_eq!(i64::from(vertex(error(-1), error(0), error(1))), eighths);
    }
    assert_eq!(vertex(900, 500, 101), 7);
    assert_eq!([vertex(5, 5, 5), vertex(1, 9, 3)], [0, 0]);
}

/// A texture that moves by a fraction of a sample keeps its detail: a key
/// frame filtered from one later frame, whose misalignment no other frame
/// cancels, is about as near to the clean frame as with whole-sample motion.
#[test]
fn fractional_motion_does_not_blur() {
    let config = Config::new(128, 64);
    let error = |pan: f64| {
        let noisy = clip(&config, 2, |i| frame(&config, i, pan, 4, i + 1), None);
        let filtered = noisy.filter(&plan(0, FrameType::Key), 10 * NOISE, 1, None);
        let clean = frame(&config, 0, pan, 0, 0);
        mse(&filtered.unwrap().samples()[0], &clean.samples()[0])
    };
    let (whole, fractional) = (error(2.0), error(2.4));
    assert!(fractional < 1.25 * whole, "{fractional} {whole}");
}

/// The filtered frame does not depend on the worker pool of the filter or of
/// the lookahead's search.
#[test]
fn worker_pools_filter_alike() {
    let mut config = Config::new(200, 136);
    config.bit_depth = BitDepth::Ten;
    let make = |i| frame(&config, i, 3.0, 9, i + 11);
    let serial = clip(&config, 5, make, None).filter(&plan(2, FrameType::Inter), NOISE, 2, None);
    assert!(serial.is_some());
    for threads in [1, 2, 8] {
        let pool = WorkerPool::new(ThreadCount::from(threads)).unwrap();
        let parallel = clip(&config, 5, make, Some(pool.clone()));
        let filtered = parallel.filter(&plan(2, FrameType::Inter), NOISE, 2, Some(&pool));
        assert!(filtered == serial, "{threads} threads");
    }
}

/// Each block at and around a plane holds the samples at the clamped positions.
#[test]
fn a_block_replicates_the_edges_of_its_plane() -> splot_recon::Result<()> {
    let (width, height, stride) = (7, 5, 9);
    let samples: Vec<u8> = (0..stride * height).map(|i| i as u8).collect();
    let plane = PlaneSlice::from_strided(&samples, stride, width, height)?;
    let (w, h) = (4, 3);
    for (x, y) in (-9..12).flat_map(|x| (-9..12).map(move |y| (x, y))) {
        let mut copy = [0u16; 12];
        PlaneRef::Eight(plane).copy_rect([x, y], (w, h), &mut copy);
        for (row, col) in (0..h).flat_map(|row| (0..w).map(move |col| (row, col))) {
            let at = |from: i32, by: usize, len: usize| (from + by as i32).clamp(0, len as i32 - 1);
            let expected = at(y, row, height) as usize * stride + at(x, col, width) as usize;
            assert_eq!(usize::from(copy[row * w + col]), expected, "{x} {y}");
        }
    }
    Ok(())
}

/// Rejecting every neighbour as a DC flash/cut returns `None` directly instead
/// of synthesizing an unfiltered copy.
#[test]
fn all_cut_neighbours_return_none_without_filtering() {
    let config = Config::new(64, 64);
    let sizes = config.plane_sizes().unwrap();
    let solid = |index: u32, sample: u16| {
        let planes = core::array::from_fn(|plane| {
            let size = sizes[plane];
            vec![sample; size.width() * size.height()]
        });
        SourceFrame::new(&config, u64::from(index), planes).unwrap()
    };
    let filtered = clip(
        &config,
        3,
        |i| solid(i, if i == 0 { 16 } else { 235 }),
        None,
    )
    .filter(&plan(0, FrameType::Key), NOISE, 2, None);
    assert!(filtered.is_none());
}

/// Zero quantization noise (lossless mode) bypasses temporal filtering.
#[test]
fn zero_noise_bypasses_filtering() {
    let config = Config::new(64, 64);
    let noisy = clip(&config, 3, |i| frame(&config, i, 0.0, 10, i + 1), None);
    assert!(
        noisy
            .filter(&plan(1, FrameType::Inter), 0, 1, None)
            .is_none()
    );
}

/// Frequency-domain Wiener shrinkage denoises noisy regions while preserving a
/// sharp mismatched edge without ghosting.
#[test]
fn wiener_preserves_sharp_edge_while_denoising_noise() {
    let config = Config::new(128, 64);
    let make = |index: u32, amp: u32| {
        let mut state = (index + 7).wrapping_mul(2_654_435_761) | 1;
        let sizes = config.plane_sizes().unwrap();
        let planes = core::array::from_fn(|p| {
            let size = sizes[p];
            let sx = usize::from(p != 0);
            (0..size.width() * size.height())
                .map(|i| {
                    let x = (i % size.width()) << sx;
                    let edge_x = if index == 2 && (32..96).contains(&x) {
                        68
                    } else {
                        64
                    };
                    let base = if p == 0 {
                        if x < edge_x { 48i32 } else { 208 }
                    } else {
                        128
                    };
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    let n = if amp == 0 {
                        0
                    } else {
                        (state % (2 * amp + 1)) as i32 - amp as i32
                    };
                    (base + n).clamp(0, 255) as u16
                })
                .collect()
        });
        SourceFrame::new(&config, u64::from(index), planes).unwrap()
    };
    let noisy = clip(&config, 5, |i| make(i, 10), None);
    let filtered = noisy
        .filter(&plan(2, FrameType::Inter), 4 * NOISE, 2, None)
        .unwrap();
    let clean = make(2, 0);
    let (src_y, flt_y, cln_y) = (
        &noisy.frames[2].samples()[0],
        &filtered.samples()[0],
        &clean.samples()[0],
    );
    let (mut flat_before, mut flat_after, mut edge_err) = (0u64, 0u64, 0u64);
    for y in 0..64 {
        for x in 0..128 {
            let i = y * 128 + x;
            if !(48..84).contains(&x) {
                flat_before += u64::from(src_y[i].abs_diff(cln_y[i])).pow(2);
                flat_after += u64::from(flt_y[i].abs_diff(cln_y[i])).pow(2);
            } else if (64..68).contains(&x) {
                edge_err += u64::from(flt_y[i].abs_diff(cln_y[i])).pow(2);
            }
        }
    }
    assert!(
        flat_after * 2 < flat_before,
        "flat: {flat_after} vs {flat_before}"
    );
    assert!(
        edge_err < 64 * 4 * 400,
        "edge ghosting too high: {edge_err}"
    );
}

/// Opposite horizontal motion across an 8-row shear boundary inside 16x16
/// blocks triggers 8x8 sub-block refinement on both luma and chroma planes.
#[test]
fn subblock_motion_denoises_luma_and_chroma_across_shear() {
    for (bit_depth, chroma) in [
        (BitDepth::Eight, PixelFormat::Yuv420),
        (BitDepth::Ten, PixelFormat::Yuv422),
        (BitDepth::Eight, PixelFormat::Yuv444),
    ] {
        let mut config = Config::new(128, 64);
        config.bit_depth = bit_depth;
        config.chroma = chroma;
        let scale = 1 << (bit_depth.bits() - 8);
        let make = |index: u32, amp: u32| {
            let sizes = config.plane_sizes().unwrap();
            let mut state = (index + 19).wrapping_mul(2_654_435_761) | 1;
            let planes = core::array::from_fn(|p| {
                let Some(&size) = sizes.get(p) else {
                    return Vec::new();
                };
                let (sx, sy) = if p == 0 {
                    (0, 0)
                } else {
                    (config.chroma.subsampling_x(), config.chroma.subsampling_y())
                };
                (0..size.width() * size.height())
                    .map(|i| {
                        let y = (i / size.width()) << sy;
                        let pan = if y < 24 { 4.0 } else { -4.0 };
                        let x = ((i % size.width()) << sx) as f64 - pan * f64::from(index);
                        let yf = y as f64;
                        let v = 128.0
                            + 45.0 * (0.23 * x + 0.07 * yf + p as f64).sin()
                            + 35.0 * (0.15 * yf - 0.06 * x).cos();
                        state ^= state << 13;
                        state ^= state >> 17;
                        state ^= state << 5;
                        let n = if amp == 0 {
                            0.0
                        } else {
                            f64::from(state % (2 * amp + 1)) - f64::from(amp)
                        };
                        ((v + n).clamp(0.0, 255.0) * f64::from(scale)).round() as u16
                    })
                    .collect()
            });
            SourceFrame::new(&config, u64::from(index), planes).unwrap()
        };
        let noisy = clip(&config, 5, |i| make(i, 12), None);
        let filtered = noisy
            .filter(&plan(2, FrameType::Inter), 16 * NOISE, 2, None)
            .unwrap();
        let clean = make(2, 0);
        for p in 0..3 {
            let before = mse(&noisy.frames[2].samples()[p], &clean.samples()[p]);
            let after = mse(&filtered.samples()[p], &clean.samples()[p]);
            assert!(
                after < 0.55 * before,
                "{bit_depth:?} {chroma:?} plane {p}: {after} vs {before}"
            );
        }
    }
}

/// Odd dimensions and 10-bit 4:4:4 filter identically across thread counts.
#[test]
fn odd_dimensions_ten_bit_444_are_thread_invariant() {
    let mut config = Config::new(135, 73);
    config.bit_depth = BitDepth::Ten;
    config.chroma = PixelFormat::Yuv444;
    let make = |i| frame(&config, i, 2.5, 10, i + 23);
    let serial =
        clip(&config, 5, make, None).filter(&plan(2, FrameType::Inter), 4 * NOISE, 2, None);
    assert!(serial.is_some());
    let pool = WorkerPool::new(ThreadCount::from(4)).unwrap();
    let parallel = clip(&config, 5, make, Some(pool.clone())).filter(
        &plan(2, FrameType::Inter),
        4 * NOISE,
        2,
        Some(&pool),
    );
    assert_eq!(parallel, serial);
}

/// Fast spatial mode (`wiener = false`) denoises panning noise cleanly on luma
/// and chroma and matches across thread counts.
#[test]
fn fast_spatial_mode_denoises_and_is_thread_invariant() {
    let config = Config::new(128, 64);
    let make = |i| frame(&config, i, 2.0, 12, i + 31);
    let noisy = clip(&config, 5, make, None);
    let sources = |display: u64| noisy.frames.get(usize::try_from(display).ok()?);
    let filtered = filter_frame_boosted(
        &noisy.lookahead,
        &sources,
        &plan(2, FrameType::Inter),
        20 * NOISE,
        [(2, 100); 2],
        [1, 1],
        None,
        false,
        false,
    )
    .unwrap();
    let clean = frame(&config, 2, 2.0, 0, 0);
    for p in 0..3 {
        let before = mse(&noisy.frames[2].samples()[p], &clean.samples()[p]);
        let after = mse(&filtered.samples()[p], &clean.samples()[p]);
        assert!(after < 0.55 * before, "plane {p}: {after} vs {before}");
    }
    let pool = WorkerPool::new(ThreadCount::from(4)).unwrap();
    let parallel = filter_frame_boosted(
        &noisy.lookahead,
        &sources,
        &plan(2, FrameType::Inter),
        20 * NOISE,
        [(2, 100); 2],
        [1, 1],
        Some(&pool),
        false,
        false,
    )
    .unwrap();
    assert_eq!(parallel, filtered);
}

/// Collaborative 2D DCT/Wiener round-trip matches full/zero shrinkage within
/// +/-1 sample across 8x8, 16x16, and 32x32 blocks at both 8-bit and 10-bit.
#[test]
fn wiener_scratch_roundtrip_and_zero_bypass() {
    let backend = crate::test_simd_backend();
    let mut wiener = WienerScratch::new_boxed();
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let scale = 1u16 << (bit_depth.bits() - 8);
        let weighting = Weighting {
            noise: 10_000_000,
            source_noise: 0,
            full: MAX_WEIGHT,
            bit_depth,
            grain_boost: false,
        };
        for (w, h) in [(8, 8), (16, 16), (32, 32), (8, 16), (16, 32)] {
            let len = w * h;
            let own: Vec<u16> = (0..len).map(|i| (100 + (i % 17) as u16) * scale).collect();
            let pred: Vec<u16> = own.iter().map(|&v| v + 8 * scale).collect();
            wiener.reset(len);
            assert!(wiener.finish(backend, (w, h), weighting).is_none());
            wiener.add_neighbour((&own, w), (&pred, w), (w, h), MAX_WEIGHT);
            let delta = wiener.finish(backend, (w, h), weighting).unwrap();
            let expected = 4 * i32::from(scale);
            for &d in delta {
                assert!(
                    (d - expected).abs() <= 1,
                    "{bit_depth:?} {w}x{h}: got {d}, expected {expected}"
                );
            }
        }
    }
}
