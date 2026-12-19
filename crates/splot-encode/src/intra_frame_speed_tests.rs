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

fn fast_me_all_filters_config(
    bit_depth: BitDepth,
    chroma: PixelFormat,
    fast_me: Option<&str>,
) -> Config {
    let mut cfg = crate::test_support::all_filters_config(136, 72, bit_depth, chroma, Vec::new());
    cfg.preset_overrides.extend([
        ("mini_gop_size".to_owned(), "4".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
    ]);
    if let Some(level) = fast_me {
        cfg.preset_overrides
            .push(("fast_me".to_owned(), level.to_owned()));
    }
    cfg
}

/// `fast_me=0` matches the default bitstream identically; levels `1..=3` and
/// asymmetric `0,1,2,3` decode identically to encoder recon with all loop
/// filters enabled and subsequent inter frames across 4:2:0 (8/10-bit) and
/// 4:4:4, and emit identical bytes on 1, 2, and 8 threads.
#[test]
fn fast_me_zero_matches_default_and_levels_decode_with_all_filters_on_all_threads() {
    use crate::test_support::{encode_base_layer, encode_units, moving_frames};

    let base_cfg = fast_me_all_filters_config(BitDepth::Eight, PixelFormat::Yuv420, None);
    let base_frames = moving_frames(&base_cfg, 6);
    let default_stream: Vec<u8> = encode_units(&base_cfg, base_frames.clone()).concat();

    let level0_cfg = fast_me_all_filters_config(BitDepth::Eight, PixelFormat::Yuv420, Some("0"));
    let level0_stream: Vec<u8> = encode_units(&level0_cfg, base_frames).concat();
    assert_eq!(
        level0_stream, default_stream,
        "fast_me=0 must match default bitstream identically"
    );

    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "420_8b"),
        (PixelFormat::Yuv420, BitDepth::Ten, "420_10b"),
        (PixelFormat::Yuv444, BitDepth::Eight, "444_8b"),
    ] {
        for level in ["1", "2", "3", "0,1,2,3"] {
            let mut cfg = fast_me_all_filters_config(bit_depth, chroma, Some(level));
            cfg.threads = splot_parallel::ThreadCount::from(1);
            let frames = moving_frames(&cfg, 6);
            let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
            let stream_1t = units_1t.concat();
            let expected = recons.concat();
            assert_same_samples(
                &decode(&stream_1t),
                &expected,
                &format!("fast_me={level} {label}"),
            );
            for threads in [2, 8] {
                let mut cfg_nt = cfg.clone();
                cfg_nt.threads = splot_parallel::ThreadCount::from(threads);
                let stream_nt = encode_units(&cfg_nt, frames.clone()).concat();
                assert_eq!(
                    stream_nt, stream_1t,
                    "fast_me={level} {label}: 1T vs {threads}T mismatch"
                );
            }
        }
    }
}

/// AVM decodes `fast_me` levels 1, 2, 3 and asymmetric `0,1,2,3` with all
/// loop filters enabled identically to splot across 4:2:0 (8/10-bit) and 4:4:4.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_fast_me_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "420_8b"),
        (PixelFormat::Yuv420, BitDepth::Ten, "420_10b"),
        (PixelFormat::Yuv444, BitDepth::Eight, "444_8b"),
    ] {
        for level in ["1", "2", "3", "0,1,2,3"] {
            let cfg = fast_me_all_filters_config(bit_depth, chroma, Some(level));
            let frames = crate::test_support::moving_frames(&cfg, 6);
            let units = crate::test_support::encode_units(&cfg, frames);
            let name = format!("fast_me_{level}_{label}").replace(',', "_");
            let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, &name);
            assert_same_samples(&avm, &decode(&units.concat()), &name);
        }
    }
}

/// Verifies `MotionSearch::new` coarse-pyramid omission, `fast_subpel` depth
/// and axis bounds, and `MotionSearch::search` across `fast_me` levels `0..=3`.
#[test]
fn fast_me_subpel_and_pyramid_search_paths() {
    use crate::gop::{frame_tools, plan};
    use crate::motion_search::MotionSearch;
    use crate::preset::PresetContext;
    use crate::test_support::moving_frames;

    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(6).unwrap();
    cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    let frames = moving_frames(&cfg, 2);
    let mut coder = IntraFrameCoder::new(&cfg).unwrap();
    coder
        .encode_frame(&frames[0], &plan(0, cfg.keyint), 100)
        .unwrap();
    let inter_plan = plan(1, cfg.keyint);
    let tools = frame_tools((&coder.preset, PresetContext::default()), &coder.tiles, 100);
    let core = inter_plan
        .header(
            &coder.sequence,
            &coder.state.references,
            100,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    let writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let syntax = writer.syntax();
    let padded = PaddedSource::new(&frames[1], cfg.chroma, 64, 64);
    let lambda = Lambda::from_qindex(100, cfg.bit_depth).unwrap();

    let make_ms = |fast_me: u8, range: u16, subpel_depth: u8| {
        let mut preset = PRESETS[6];
        preset.fast_me = Levels::all(fast_me);
        preset.motion_range = Levels::all(range);
        preset.subpel_depth = subpel_depth;
        preset.eighth_pel_max_qindex = 255;
        MotionSearch::new(
            syntax,
            &padded,
            (&preset, PresetContext::default()),
            lambda,
            Vec::new(),
        )
        .unwrap()
        .unwrap()
    };

    assert_eq!(make_ms(0, 16, 3).max_pyramid_level(), 2);
    assert_eq!(make_ms(1, 16, 3).max_pyramid_level(), 0);
    assert_eq!(make_ms(1, 24, 3).max_pyramid_level(), 2);
    assert_eq!(make_ms(2, 24, 3).max_pyramid_level(), 0);
    assert_eq!(make_ms(3, 24, 3).max_pyramid_level(), 0);

    let block = (16, 16, 16, 16);
    let seed_mv = MotionVector { row: -16, col: -24 };
    let zero = MotionVector::default();

    for fast_me in [1, 2, 3] {
        let ms0 = make_ms(fast_me, 16, 0);
        assert_eq!(
            ms0.probe_fast_subpel(syntax, 0, block, seed_mv, zero, false)
                .unwrap(),
            seed_mv
        );
    }

    let ms1 = make_ms(1, 24, 3);
    let mv1 = ms1.search(syntax, 0, block, &[seed_mv], zero).unwrap();
    let mv1_diag = ms1
        .probe_fast_subpel(syntax, 0, block, seed_mv, zero, false)
        .unwrap();
    assert_ne!(mv1_diag, seed_mv);
    assert_ne!(mv1, zero);

    let ms2 = make_ms(2, 16, 3);
    let mv2 = ms2
        .probe_fast_subpel(syntax, 0, block, seed_mv, zero, false)
        .unwrap();
    assert_eq!(
        (mv2.row % 4, mv2.col % 4),
        (0, 0),
        "level 2 caps at half-pel"
    );

    let ms3 = make_ms(3, 16, 3);
    let mv3_v = ms3
        .probe_fast_subpel(syntax, 0, block, seed_mv, zero, true)
        .unwrap();
    assert_eq!(mv3_v.col, seed_mv.col, "level 3 vertical probes row only");
    assert_eq!(mv3_v.row % 4, 0);
    let mv3_h = ms3
        .probe_fast_subpel(syntax, 0, block, seed_mv, zero, false)
        .unwrap();
    assert_eq!(mv3_h.row, seed_mv.row, "level 3 horizontal probes col only");
    assert_eq!(mv3_h.col % 4, 0);
}
