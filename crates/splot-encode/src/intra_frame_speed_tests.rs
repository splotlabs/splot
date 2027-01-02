// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streams of the fast preset rows as they ship, without the tool overrides
//! of the other tests.

use super::*;
use splot_recon::ReconSample;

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

/// Presets 8 to 10 deblock every coded frame of a panning clip. Its leaf
/// frames code CDEF at presets 8 and 9, but those of a still clip do not. Its
/// middle frame uses restoration at presets 8 and 9.
#[test]
fn fast_rows_filter_their_mid_and_leaf_frames() {
    let still_frame: fn(&Config, u32) -> SourceFrame = |config, _| panning_frame(config, 0);
    for preset in 8..=10 {
        let filters = |frame| {
            let mut config = config(200, 136, BitDepth::Eight, preset, 160);
            config.preset_overrides.clear();
            let coder = IntraFrameCoder::new(&config).unwrap();
            let (units, expected, cores, _) =
                super::carry::planned_stream_of(&config, coder, frame, 160);
            assert_same_samples(&decode(&units), &expected, &format!("preset {preset}"));
            let deblocked = cores.iter().all(|core| {
                core.deblocking_filter_params
                    .as_ref()
                    .is_some_and(|params| params.apply_deblocking_filter[0])
            });
            let mut leaves = cores
                .iter()
                .filter(|core| core.refresh_frame_flags == Some(0));
            let leaf_cdef = leaves.any(|core| {
                core.cdef_params
                    .as_ref()
                    .is_some_and(|params| params.cdef_frame_enable)
            });
            let mid = &cores[2];
            assert_eq!(mid.display_order_hint(), Some(2));
            let restored = mid.lr_params.as_ref().is_some_and(|params| params.uses_lr);
            (deblocked, leaf_cdef, restored)
        };
        assert_eq!(
            filters(panning_frame),
            (true, preset < 10, preset < 10),
            "p{preset}"
        );
        assert!(!filters(still_frame).1, "p{preset}");
    }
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
        .flat_map(|frame| {
            frame
                .samples()
                .into_iter()
                .flatten()
                .map(|sample| sample as u8)
        })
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
    let avmdec = required_avm_decoder();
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

/// Verifies `MotionSearch::new` coarse-pyramid omission, `subpel_refine` depth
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
    let padded = Source::new(&frames[1], cfg.chroma, 64, 64);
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
    assert_eq!(make_ms(1, 24, 3).max_pyramid_level(), 0);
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

    let ms2_half = make_ms(2, 16, 1);
    let mv2_half = ms2_half
        .probe_fast_subpel(syntax, 0, block, seed_mv, zero, false)
        .unwrap();
    assert_eq!(
        (mv2_half.row % 4, mv2_half.col % 4),
        (0, 0),
        "subpel_depth 1 caps level 2 at half-pel"
    );
    let ms2 = make_ms(2, 16, 3);
    let mv2 = ms2
        .probe_fast_subpel(syntax, 0, block, seed_mv, zero, false)
        .unwrap();
    assert_ne!(mv2, seed_mv, "level 2 subpel explores beyond integer seed");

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

/// `NoResidual` scales chroma residual estimates with `chroma_lambda_pct` and
/// subsampling while keeping luma invariant, and replaces every TU's
/// reconstructed samples on multi-TU `128x128` intra blocks.
#[test]
fn estimated_trial_scales_chroma_lambda_and_reconstructs_multi_tu_intra() {
    use crate::encoder_syntax::IntraModes;
    use crate::gop::{frame_tools, plan};
    use crate::mode_decision::TrialCoder;
    use crate::preset::PresetContext;
    use crate::tile_writer::LeafChoice;

    for chroma in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let mut cfg = config(128, 128, BitDepth::Eight, 6, 120);
        cfg.chroma = chroma;
        let frame = synthetic_frame(&cfg, 9);
        let coder = IntraFrameCoder::new(&cfg).unwrap();
        let key_plan = plan(0, cfg.keyint);
        let tools = frame_tools((&coder.preset, PresetContext::default()), &coder.tiles, 120);
        let core = key_plan
            .header(
                &coder.sequence,
                &coder.state.references,
                120,
                &FrameFilterParams::default(),
                tools,
            )
            .unwrap();
        let mut writer =
            KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
        let root = writer.next_superblock_root().unwrap();
        assert_eq!(root.dimensions().unwrap(), (128, 128));
        writer.syntax_mut().begin_superblock(root);
        let leaf = writer.syntax().leaf(root).unwrap();
        let start = writer.syntax_mut().snapshot(root).unwrap();
        let padded = install_source(writer.syntax_mut(), &frame, chroma);
        let lambda = Lambda::from_qindex(120, cfg.bit_depth).unwrap();

        let mut run = |pct: u8, planes: core::ops::Range<usize>| {
            let preset = PresetParams {
                chroma_lambda_pct: pct,
                ..PRESETS[6]
            };
            let mut residual =
                SourceResidualCoder::new(padded.subsampling(), 120, cfg.bit_depth, &preset, lambda);
            writer.syntax_mut().restore(&start).unwrap();
            let mut trial =
                TrialCoder::new(writer.syntax_mut(), &mut residual, &preset, lambda, None);
            trial
                .estimated_trial(&leaf, LeafChoice::DC, planes)
                .unwrap()
        };

        let luma_60 = run(60, 0..1);
        let luma_100 = run(100, 0..1);
        let luma_160 = run(160, 0..1);
        assert_eq!(
            luma_60, luma_100,
            "{chroma:?}: luma must ignore chroma_lambda_pct"
        );
        assert_eq!(
            luma_100, luma_160,
            "{chroma:?}: luma must ignore chroma_lambda_pct"
        );

        let chroma_60 = run(60, 1..3);
        let chroma_100 = run(100, 1..3);
        let chroma_160 = run(160, 1..3);
        assert!(
            chroma_60.distortion < chroma_100.distortion
                && chroma_100.distortion < chroma_160.distortion,
            "{chroma:?}: expected chroma distortion 60 < 100 < 160, got {}, {}, {}",
            chroma_60.distortion,
            chroma_100.distortion,
            chroma_160.distortion
        );
        let all_100 = run(100, 0..3);
        assert_eq!(
            all_100.distortion,
            luma_100.distortion + chroma_100.distortion
        );
        let all_60 = run(60, 0..3);
        let (sx, sy) = padded.subsampling();
        let chroma_lambda_60 = lambda.for_chroma_at_q8(60, sx, sy, 120);
        let expected_60 =
            luma_60.distortion + lambda.weight_chroma_sse(chroma_lambda_60, chroma_60.distortion);
        assert!(
            all_60.distortion.abs_diff(expected_60) <= 16,
            "{chroma:?}: all_60 {} vs expected {expected_60}",
            all_60.distortion
        );
        assert!(all_60.distortion > luma_60.distortion + chroma_60.distortion);

        let blocks = writer
            .syntax_mut()
            .plan_leaf(&leaf, IntraModes::DC)
            .unwrap();
        let luma_tus = blocks.iter().filter(|tx| tx.plane == 0).count();
        assert_eq!(
            luma_tus, 4,
            "{chroma:?}: 128x128 intra must span 4 64x64 luma TUs"
        );
        for tx in &blocks {
            let (log2_w, log2_h) = crate::encoder_syntax::tx_log2(tx.tx_size).unwrap();
            let (w, h) = (1usize << log2_w, 1usize << log2_h);
            let recon = writer.syntax().samples.copy(tx).unwrap();
            let source: Vec<_> = by_depth!(&padded, padded => {
                let (source, stride) = padded.at(tx);
                let rows = source.chunks(stride).take(h);
                rows.map(|row| row[..w].iter().map(|sample| sample.to_u16()).collect::<Vec<_>>())
                    .collect()
            });
            for (row, src_row) in recon.chunks_exact(w).zip(source) {
                assert_eq!(
                    row, src_row,
                    "{chroma:?} plane {} at ({}, {}) was not replaced with source",
                    tx.plane, tx.x, tx.y
                );
            }
        }
    }
}

/// `uses_estimate` enables residual estimation for normal lossy presets at `p8..=p10`
/// and disables it for `p0..=p7`, lossless DPCM, and lossy screen tools.
#[test]
fn uses_estimate_gates_lossless_and_screen_tools() {
    use crate::gop::{frame_tools, plan};
    use crate::intrabc::BvSearch;
    use crate::mode_decision::estimate_search::uses_estimate;
    use crate::preset::PresetContext;

    let setup = |qp: u16, preset_id: u8| {
        let mut cfg = config(64, 64, BitDepth::Eight, preset_id, qp);
        cfg.preset_overrides.clear();
        if qp == 0 {
            cfg.preset_overrides
                .push(("lossless_dpcm".to_owned(), "true".to_owned()));
        }
        let frame = panning_frame(&cfg, 0);
        let coder = IntraFrameCoder::new(&cfg).unwrap();
        let key_plan = plan(0, cfg.keyint);
        let mut tools = frame_tools(
            (&coder.preset, PresetContext::default()),
            &coder.tiles,
            u32::from(qp),
        );
        if qp == 0 {
            tools.0.tx_mode = splot_core::headers::frame::TxMode::Only4x4;
        }
        let core = key_plan
            .header(
                &coder.sequence,
                &coder.state.references,
                u32::from(qp),
                &FrameFilterParams::default(),
                tools,
            )
            .unwrap();
        let writer =
            KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
        let padded = Source::new(&frame, cfg.chroma, 128, 128);
        (cfg, coder.preset, writer, padded)
    };

    let (cfg, p8, writer, padded) = setup(100, 8);
    let lambda = Lambda::from_qindex(100, cfg.bit_depth).unwrap();
    let bv = BvSearch::of_source(&padded, writer.syntax().superblock_size4() * 4);
    let mut residual =
        SourceResidualCoder::new(padded.subsampling(), 100, cfg.bit_depth, &p8, lambda);
    assert!(uses_estimate(&p8, writer.syntax(), &residual));
    assert!(!uses_estimate(&PRESETS[7], writer.syntax(), &residual));

    let mut palette = p8;
    palette.palette = true;
    assert!(!uses_estimate(&palette, writer.syntax(), &residual));
    let mut fsc = p8;
    fsc.fsc = true;
    assert!(!uses_estimate(&fsc, writer.syntax(), &residual));
    let mut idtx = p8;
    idtx.idtx_intra = true;
    assert!(!uses_estimate(&idtx, writer.syntax(), &residual));

    residual.intrabc = Some(&bv);
    assert!(!uses_estimate(&p8, writer.syntax(), &residual));

    let (_, _, lossy_writer, _) = setup(100, 8);
    let (_, _, lossless_writer, lossless_padded) = setup(0, 8);
    let lossless_residual = SourceResidualCoder::new(
        lossless_padded.subsampling(),
        0,
        BitDepth::Eight,
        &p8,
        Lambda::from_qindex(1, BitDepth::Eight).unwrap(),
    );
    assert!(uses_estimate(
        &p8,
        lossy_writer.syntax(),
        &SourceResidualCoder::new(padded.subsampling(), 100, BitDepth::Eight, &p8, lambda)
    ));
    assert!(!uses_estimate(
        &p8,
        lossless_writer.syntax(),
        &lossless_residual
    ));
}

fn drawn_screen_frames(cfg: &Config, count: usize) -> Vec<SourceFrame> {
    let sizes = cfg.plane_sizes().unwrap();
    let scale = cfg.bit_depth.max_sample() / 255;
    (0..count)
        .map(|f| {
            let planes = core::array::from_fn(|p| {
                let Some(&size) = sizes.get(p) else {
                    return Vec::new();
                };
                let (w, h) = (size.width(), size.height());
                (0..h)
                    .flat_map(|y| {
                        (0..w).map(move |x| {
                            let sx = (x + f * 2) % w;
                            if p == 0 {
                                if (sx * 7 + y * 3) % 11 < 3 {
                                    24 * scale
                                } else {
                                    228 * scale
                                }
                            } else if sx < w / 2 {
                                110 * scale
                            } else {
                                146 * scale
                            }
                        })
                    })
                    .collect()
            });
            SourceFrame::new(cfg, f as u64, planes).unwrap()
        })
        .collect()
}

/// Screen content at `p6` gates off residual estimation (matching
/// `estimate_residual=false` byte-identically), decodes to encoder recon with
/// all loop filters and inter frames, and emits identical bytes on 1, 2, and 8
/// threads. Likewise `p6` with `chroma_lambda_pct=60` decodes and is deterministic
/// across 4:2:0 (8/10-bit), 4:2:2, and 4:4:4.
#[test]
fn p6_screen_and_chroma_lambda_decode_and_are_thread_deterministic() {
    use crate::test_support::{encode_base_layer, encode_units, moving_frames};

    for (chroma, label) in [
        (PixelFormat::Yuv420, "screen_420"),
        (PixelFormat::Yuv444, "screen_444"),
    ] {
        let mut cfg = Config::new(136, 72);
        cfg.preset = Preset::new(6).unwrap();
        cfg.chroma = chroma;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
        cfg.preset_overrides = vec![
            ("mini_gop_size".to_owned(), "4".to_owned()),
            ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
        ];
        let frames = drawn_screen_frames(&cfg, 5);
        let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
        let stream_1t = units_1t.concat();
        assert_same_samples(&decode(&stream_1t), &recons.concat(), label);

        let mut no_est = cfg.clone();
        no_est
            .preset_overrides
            .push(("estimate_residual".to_owned(), "false".to_owned()));
        let stream_no_est = encode_units(&no_est, frames.clone()).concat();
        assert_eq!(
            stream_1t, stream_no_est,
            "{label}: screen tools must bypass estimate_residual"
        );

        for threads in [2, 8] {
            let mut cfg_nt = cfg.clone();
            cfg_nt.threads = splot_parallel::ThreadCount::from(threads);
            assert_eq!(
                encode_units(&cfg_nt, frames.clone()).concat(),
                stream_1t,
                "{label}: 1T vs {threads}T mismatch"
            );
        }
    }

    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "420_8b"),
        (PixelFormat::Yuv420, BitDepth::Ten, "420_10b"),
        (PixelFormat::Yuv422, BitDepth::Eight, "422_8b"),
        (PixelFormat::Yuv444, BitDepth::Eight, "444_8b"),
    ] {
        let mut cfg = Config::new(136, 72);
        cfg.preset = Preset::new(6).unwrap();
        cfg.chroma = chroma;
        cfg.bit_depth = bit_depth;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
        cfg.preset_overrides = vec![
            ("mini_gop_size".to_owned(), "4".to_owned()),
            ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
            ("chroma_lambda_pct".to_owned(), "60".to_owned()),
            ("cctx".to_owned(), "true".to_owned()),
        ];
        let frames = moving_frames(&cfg, 5);
        let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
        let stream_1t = units_1t.concat();
        assert_same_samples(&decode(&stream_1t), &recons.concat(), label);
        for threads in [2, 8] {
            let mut cfg_nt = cfg.clone();
            cfg_nt.threads = splot_parallel::ThreadCount::from(threads);
            assert_eq!(
                encode_units(&cfg_nt, frames.clone()).concat(),
                stream_1t,
                "p6 chroma_lambda_pct=60 {label}: 1T vs {threads}T mismatch"
            );
        }
    }
}

/// AVM decodes `p6` `chroma_lambda_pct=60` and `p6` screen-content streams
/// identically to `splot decode`.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_p6_chroma_lambda_and_screen_like_splot() {
    use crate::test_support::{encode_units, moving_frames};

    let avmdec = required_avm_decoder();
    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "p6_cl60_420_8b"),
        (PixelFormat::Yuv420, BitDepth::Ten, "p6_cl60_420_10b"),
        (PixelFormat::Yuv444, BitDepth::Eight, "p6_cl60_444_8b"),
    ] {
        let mut cfg = Config::new(136, 72);
        cfg.preset = Preset::new(6).unwrap();
        cfg.chroma = chroma;
        cfg.bit_depth = bit_depth;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
        cfg.preset_overrides = vec![
            ("mini_gop_size".to_owned(), "4".to_owned()),
            ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
            ("chroma_lambda_pct".to_owned(), "60".to_owned()),
            ("cctx".to_owned(), "true".to_owned()),
        ];
        let frames = moving_frames(&cfg, 5);
        let units = encode_units(&cfg, frames);
        let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, label);
        assert_same_samples(&avm, &decode(&units.concat()), label);
    }
    for (chroma, label) in [
        (PixelFormat::Yuv420, "p6_screen_420"),
        (PixelFormat::Yuv444, "p6_screen_444"),
    ] {
        let mut cfg = Config::new(136, 72);
        cfg.preset = Preset::new(6).unwrap();
        cfg.chroma = chroma;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
        cfg.preset_overrides = vec![
            ("mini_gop_size".to_owned(), "4".to_owned()),
            ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
        ];
        let frames = drawn_screen_frames(&cfg, 5);
        let units = encode_units(&cfg, frames);
        let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Eight, label);
        assert_same_samples(&avm, &decode(&units.concat()), label);
    }
}
