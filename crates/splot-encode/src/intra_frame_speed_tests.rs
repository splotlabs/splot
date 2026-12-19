// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streams of the fast preset rows as they ship, without the tool overrides
//! of the other tests.

use super::*;

/// Every preset from 6 codes runs of mini-GOPs up to a key frame and a short
/// last one, at each chroma format, that decode to the encoder recon with the
/// same bytes on 1, 2 and 8 threads.
#[test]
fn fast_rows_decode_to_the_encoder_recon_on_any_thread_count() {
    let formats = [
        (PixelFormat::Yuv420, BitDepth::Eight, 120),
        (PixelFormat::Yuv444, BitDepth::Ten, 60),
        (PixelFormat::Yuv420, BitDepth::Ten, 200),
        (PixelFormat::Yuv422, BitDepth::Eight, 150),
        (PixelFormat::Yuv420, BitDepth::Eight, 90),
    ];
    each_case((6..=10).zip(formats), |(preset, (chroma, depth, qp))| {
        let encode = |threads: usize| {
            let mut config = config(200, 136, depth, preset, qp);
            config.preset_overrides.clear();
            config.chroma = chroma;
            config.keyint = core::num::NonZeroU32::new(30).unwrap();
            config.threads = splot_parallel::ThreadCount::from(threads);
            let frames = (0..37).map(|index| panning_frame(&config, index));
            encode_frames(&config, frames)
        };
        let (units, recon) = encode(1);
        let case = format!("preset {preset} {chroma:?} {depth:?}");
        assert_same_samples(&decode(&units.concat()), &recon, &case);
        for threads in [2, 8] {
            assert!(encode(threads).0 == units, "{case}: {threads} threads");
        }
    });
}

/// A key frame interval longer than the order-hint window keeps a shown frame
/// near enough for the decoder to derive every order hint.
#[test]
fn fast_rows_code_more_frames_than_the_order_hint_window() {
    each_case([6, 10], |preset| {
        let mut config = config(32, 32, BitDepth::Eight, preset, 160);
        config.preset_overrides.clear();
        config.keyint = core::num::NonZeroU32::new(600).unwrap();
        let frames = (0..530).map(|index| panning_frame(&config, index));
        let (units, recon) = encode_frames(&config, frames);
        assert_eq!(units.len(), 530);
        assert_same_samples(&decode(&units.concat()), &recon, &format!("{preset}"));
    });
}

/// A lossless stream of a fast row, whose search keeps the exact residual,
/// decodes to its source.
#[test]
fn a_lossless_fast_row_decodes_to_the_source() {
    let mut config = config(136, 72, BitDepth::Eight, 8, 0);
    config.preset_overrides = vec![("lossless_dpcm".to_owned(), "true".to_owned())];
    let frames: Vec<SourceFrame> = (0..9).map(|index| panning_frame(&config, index)).collect();
    let source: Vec<u8> = frames
        .iter()
        .flat_map(|frame| frame.planes().iter().flatten().map(|&sample| sample as u8))
        .collect();
    let (units, recon) = encode_frames(&config, frames.into_iter());
    assert_same_samples(&recon, &source, "recon");
    assert_same_samples(&decode(&units.concat()), &source, "decoded");
}
