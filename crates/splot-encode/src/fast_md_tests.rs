// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit, determinism, loop-filter skip, empty-level, and decoder-oracle tests
//! for `PresetParams::fast_md`.

use splot_recon::InterpolationFilter;

use crate::encoder_syntax::{CompoundMode, InterMode, InterPrediction};
use crate::lookahead::Lookahead;
use crate::preset::PresetContext;
use crate::rd::{Bits, Lambda, RdCost};
use crate::test_support::{
    all_filters_config, assert_same_samples, avm_decode, decode, encode_base_layer, encode_units,
    moving_frames, required_avm_decoder,
};
use crate::trace::{
    CommittedData, DecisionEvent, DecisionKind, DecisionTraceRequest, LeafPrediction,
};
use crate::{
    BitDepth, Config, Encoder, PixelFormat, Preset, RateControlMode, SourceFrame, TileLayout,
};

fn fast_md_config(
    bit_depth: BitDepth,
    chroma: PixelFormat,
    fast_md: Option<&str>,
    fast_partition: u8,
    filters: bool,
) -> Config {
    let mut cfg = if filters {
        all_filters_config(136, 72, bit_depth, chroma, Vec::new())
    } else {
        let mut c = Config::new(136, 72);
        c.preset = Preset::new(10).unwrap();
        c.chroma = chroma;
        c.bit_depth = bit_depth;
        c.rate_control = RateControlMode::ConstantQp { qp: 140 };
        c.preset_overrides = vec![
            ("cdef_strengths".to_owned(), "0".to_owned()),
            ("ccso_candidates".to_owned(), "0".to_owned()),
            ("lr_tools_disable".to_owned(), "1,1,1".to_owned()),
            ("gdf_candidates".to_owned(), "0".to_owned()),
        ];
        c
    };
    cfg.preset_overrides.extend([
        ("mini_gop_size".to_owned(), "4".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
        ("fast_me".to_owned(), "3".to_owned()),
        ("fast_partition".to_owned(), fast_partition.to_string()),
    ]);
    if let Some(level) = fast_md {
        cfg.preset_overrides
            .push(("fast_md".to_owned(), level.to_owned()));
    }
    cfg
}

#[test]
fn fast_md_zero_matches_default_and_levels_decode_on_all_threads() {
    let base_cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, None, 4, true);
    let base_frames = moving_frames(&base_cfg, 6);
    let default_stream: Vec<u8> = encode_units(&base_cfg, base_frames.clone()).concat();

    let level0_cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("0"), 4, true);
    let level0_stream: Vec<u8> = encode_units(&level0_cfg, base_frames).concat();
    assert_eq!(
        level0_stream, default_stream,
        "fast_md=0 must match default bitstream identically"
    );

    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "420_8b"),
        (PixelFormat::Yuv420, BitDepth::Ten, "420_10b"),
        (PixelFormat::Yuv444, BitDepth::Eight, "444_8b"),
    ] {
        for (level, fast_part, filters) in [
            ("1", 4, true),
            ("2", 4, true),
            ("2", 4, false),
            ("2", 0, false),
            ("3", 4, true),
            ("0,1,2,3", 4, true),
        ] {
            let mut cfg = fast_md_config(bit_depth, chroma, Some(level), fast_part, filters);
            cfg.threads = splot_parallel::ThreadCount::from(1);
            let frames = moving_frames(&cfg, 6);
            let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
            let stream_1t = units_1t.concat();
            let expected = recons.concat();
            let tag = format!("fast_md={level} fp={fast_part} f={filters} {label}");
            assert_same_samples(&decode(&stream_1t), &expected, &tag);
            for threads in [2, 8] {
                let mut cfg_nt = cfg.clone();
                cfg_nt.threads = splot_parallel::ThreadCount::from(threads);
                let stream_nt = encode_units(&cfg_nt, frames.clone()).concat();
                assert_eq!(stream_nt, stream_1t, "{tag}: 1T vs {threads}T mismatch");
            }
        }
    }
}

#[test]
fn fast_md_with_sdp_and_high_qp_empty_levels_decodes_like_recon() {
    for (qp, sdp) in [(230, "false"), (160, "true")] {
        let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
        cfg.rate_control = RateControlMode::ConstantQp { qp };
        cfg.preset_overrides.extend([
            ("sdp".to_owned(), sdp.to_owned()),
            ("tcq".to_owned(), "true".to_owned()),
            ("rdoq".to_owned(), "false".to_owned()),
        ]);
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let frames = moving_frames(&cfg, 5);
        let (units, recons) = encode_base_layer(&cfg, frames);
        assert_same_samples(
            &decode(&units.concat()),
            &recons.concat(),
            &format!("qp={qp} sdp={sdp}"),
        );
    }
}

#[test]
fn loop_filter_skips_replay_when_tile_filters_are_disabled() {
    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(6).unwrap();
    cfg.preset_overrides = vec![
        ("cdef_strengths".to_owned(), "0".to_owned()),
        ("ccso_candidates".to_owned(), "0".to_owned()),
        ("lr_tools_disable".to_owned(), "1,1,1".to_owned()),
        ("gdf_candidates".to_owned(), "0".to_owned()),
        ("fast_filter_search".to_owned(), "0".to_owned()),
    ];
    let resolved = cfg.resolve().unwrap();
    let coder = crate::intra_frame::IntraFrameCoder::new(&cfg).unwrap();
    assert!(!crate::loop_filter::may_need_tile_replay(
        &coder.sequence,
        &resolved.normal.params,
        PresetContext::default(),
        120,
    ));

    let frames = moving_frames(&cfg, 4);
    let (units, recons) = encode_base_layer(&cfg, frames);
    assert_same_samples(
        &decode(&units.concat()),
        &recons.concat(),
        "no_tile_filters",
    );
}

/// A superblock delta and a segment can together take a superblock of a lossy frame to qindex 0.
#[test]
fn the_guide_of_a_lossy_frame_is_lossy() {
    let preset = crate::test_support::tool_row(0);
    for (frame, lossless) in [(1, false), (0, true)] {
        let lambda = Lambda::from_qindex(frame, BitDepth::Eight).unwrap();
        let new = crate::intra_frame::SourceResidualCoder::new;
        let mut coder = new((1, 1), frame, BitDepth::Eight, preset, lambda);
        coder.set_quantizer(0, lambda);
        let guide = crate::fast_md::guide_coder(&coder, preset, lambda);
        assert_eq!(guide.lossless, lossless);
    }
}

/// The single pass analyses an HD frame like the other rows: the same intra
/// costs, and vectors of one sample.
#[test]
fn fast_md_lookahead_is_exact_on_hd() {
    let analysed = [4, 10].map(|preset| {
        let mut cfg = Config::new(1280, 720);
        cfg.preset = Preset::new(preset).unwrap();
        let mut lookahead = Lookahead::new(&cfg, cfg.preset.params(), None);
        assert_eq!((lookahead.grid(), lookahead.block_luma()), ((80, 45), 16));
        for (display, shift) in [(0, 0), (1, 5)] {
            lookahead.push(&crate::hme::tests::smooth(&cfg, shift), display);
        }
        lookahead.motion(1, 0).unwrap();
        let motion = lookahead.kept_motion((1, 0)).unwrap();
        let (_, blocks) = motion.blocks(1);
        let exact =
            |motion: &&crate::kernels::motion::Motion| motion.mv == [-5, 0] && motion.sad == 0;
        let found = blocks.iter().filter(exact).count();
        assert!(2 * found > blocks.len(), "preset {preset}: {found}");
        lookahead.intra(1).unwrap().to_vec()
    });
    assert_eq!(analysed[0], analysed[1]);
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_fast_md_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "420_8b"),
        (PixelFormat::Yuv420, BitDepth::Ten, "420_10b"),
        (PixelFormat::Yuv444, BitDepth::Eight, "444_8b"),
    ] {
        for (level, filters) in [("1", true), ("2", true), ("2", false), ("0,1,2,3", true)] {
            let cfg = fast_md_config(bit_depth, chroma, Some(level), 4, filters);
            let frames = moving_frames(&cfg, 6);
            let units = encode_units(&cfg, frames);
            let name = format!("fast_md_{level}_f{}_{label}", u8::from(filters)).replace(',', "_");
            let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, &name);
            assert_same_samples(&avm, &decode(&units.concat()), &name);
        }
    }
}

#[test]
fn fast_md_review_fixes_regression() {
    use crate::encoder_syntax::{
        CoeffLevels, EncoderReferences, IntraModes, IntraTileSyntax, TxType,
    };
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    let mut grid = CoeffLevels::new(4, 4, TxType::HDct).unwrap();
    grid.set(0, 0, 9).unwrap();
    assert_eq!(grid.level()[0], 9);
    grid.set(0, 0, 0).unwrap();
    assert_eq!(grid.level()[0], 0);

    let mut cdef_cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, true);
    cdef_cfg.preset_overrides.extend([
        ("fast_filter_search".to_owned(), "3".to_owned()),
        ("cdef_strengths".to_owned(), "1".to_owned()),
    ]);
    let frames = moving_frames(&cdef_cfg, 4);
    let (units, recons) = encode_base_layer(&cdef_cfg, frames);
    assert_same_samples(
        &decode(&units.concat()),
        &recons.concat(),
        "fast_md_cdef_sampled_single_set",
    );

    let mut tx_cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("0"), 1, false);
    tx_cfg.preset_overrides.extend([
        ("reduced_tx_set".to_owned(), "0".to_owned()),
        ("tx_type_depth".to_owned(), "1".to_owned()),
    ]);
    let tx_frames = moving_frames(&tx_cfg, 4);
    let (tx_units, tx_recons) = encode_base_layer(&tx_cfg, tx_frames);
    assert_same_samples(
        &decode(&tx_units.concat()),
        &tx_recons.concat(),
        "tx_1d_eob1_context",
    );

    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags::default(),
    })
    .unwrap();
    let core = build_key_frame_header(
        &seq,
        96,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let refs = EncoderReferences::new(&seq).unwrap();
    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let leaf = syntax.leaf(root).unwrap();
    let tx = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap()[0];
    let mut empty_sink = crate::symbol_encoder::SymbolEncoder::default();
    let mut small_grid = CoeffLevels::new(4, 4, TxType::DctDct).unwrap();
    for input in [(&[][..], 4, 1), (&[1; 64][..], 8, 2)] {
        assert!(
            syntax
                .code_coeff_levels(&tx, &mut small_grid, input, |cdf, val| {
                    crate::tile_writer::coeffs::write_symbol(&mut empty_sink, cdf, val)
                })
                .is_err()
        );
    }
}

fn screen_like_frames(config: &Config, count: usize) -> Vec<SourceFrame> {
    let sizes = config.plane_sizes().unwrap();
    (0..count)
        .map(|f| {
            let planes = core::array::from_fn(|plane| {
                let sz = sizes[plane];
                let mut out =
                    vec![if plane == 0 { 240u16 } else { 128u16 }; sz.width() * sz.height()];
                if plane == 0 {
                    for y in 0..sz.height() {
                        for x in 0..sz.width() {
                            let sx = x + f * 4;
                            if (8..56).contains(&sx) && (8..40).contains(&y) && ((sx + y) % 5 == 0)
                            {
                                out[y * sz.width() + x] = 20;
                            } else if x > 64 && y > 32 && (x / 8 + y / 8 + f).is_multiple_of(3) {
                                out[y * sz.width() + x] = 180;
                            }
                        }
                    }
                }
                out
            });
            SourceFrame::new(config, f as u64, planes).unwrap()
        })
        .collect()
}

fn stage3_frames(cfg: &mut Config, is_screen: bool) -> (Vec<SourceFrame>, &'static str) {
    cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "1".into()),
        ("bitrate_mini_gop_size".into(), "1".into()),
        ("fast_filter_search".into(), "3".into()),
        ("cdef_strengths".into(), "4".into()),
        ("min_block_log2".into(), "3,3,3,4".into()),
    ]);
    if is_screen {
        cfg.preset_overrides.extend([
            ("palette".into(), "true".into()),
            ("fsc".into(), "true".into()),
            ("intrabc".into(), "true".into()),
        ]);
        (screen_like_frames(cfg, 4), "stage3-screen")
    } else {
        (moving_frames(cfg, 4), "stage3-natural")
    }
}

#[test]
fn fast_md_stage3_walk_scratch_and_screen_determinism() {
    for (is_screen, qp) in [(false, 144), (true, 110)] {
        let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
        cfg.width = 256;
        cfg.height = 144;
        cfg.tiles = crate::config::TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        cfg.rate_control = RateControlMode::ConstantQp { qp };
        let (frames, tag) = stage3_frames(&mut cfg, is_screen);
        let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
        let stream_1t = units_1t.concat();
        assert_same_samples(&decode(&stream_1t), &recons.concat(), tag);
        for threads in [2usize, 8] {
            let mut cfg_nt = cfg.clone();
            cfg_nt.threads = splot_parallel::ThreadCount::from(threads);
            assert_eq!(
                encode_units(&cfg_nt, frames.clone()).concat(),
                stream_1t,
                "stage3 mismatch for threads={threads} screen={is_screen}"
            );
        }
    }
}

#[test]
fn fast_md_stage3_level1_inter_and_cfl_decode_match() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("1"), 2, false);
    cfg.rate_control = RateControlMode::ConstantQp { qp: 96 };
    cfg.preset_overrides
        .push(("compound_candidates".into(), "2".into()));
    let frames = moving_frames(&cfg, 4);
    let (units, recons) = encode_base_layer(&cfg, frames);
    assert_same_samples(
        &decode(&units.concat()),
        &recons.concat(),
        "stage3-level1-cfl",
    );
}

#[test]
fn fast_md_stage3_single_frame_lookahead() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
    cfg.width = 640;
    cfg.height = 360;
    cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "1".into()),
        ("bitrate_mini_gop_size".into(), "1".into()),
        ("lookahead_frames".into(), "1".into()),
        ("fast_filter_search".into(), "3".into()),
        ("cdef_strengths".into(), "4".into()),
    ]);
    let frames = moving_frames(&cfg, 3);
    let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
    let stream_1t = units_1t.concat();
    assert_same_samples(&decode(&stream_1t), &recons.concat(), "stage3-single-frame");
    let mut cfg_2t = cfg.clone();
    cfg_2t.threads = splot_parallel::ThreadCount::from(2);
    assert_eq!(encode_units(&cfg_2t, frames).concat(), stream_1t);
}

#[test]
#[ignore = "requires avmdec oracle"]
fn avm_decodes_fast_md_stage3_and_screen_like_splot() {
    let avmdec = required_avm_decoder();
    for is_screen in [false, true] {
        let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
        cfg.rate_control = RateControlMode::ConstantQp { qp: 128 };
        let (frames, tag) = stage3_frames(&mut cfg, is_screen);
        let units = encode_units(&cfg, frames);
        let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Eight, tag);
        assert_same_samples(&avm, &decode(&units.concat()), tag);
    }
}

#[test]
fn fast_zero_cache_rounding_thresholds_and_chroma_quality() {
    let mut cache = crate::fast_md::FastZeroCache::default();
    assert_eq!(cache.rounding_q8(true, 140), 96);
    assert_eq!(cache.rounding_q8(false, 80), 96);

    cache.configure(true, false);
    assert_eq!(cache.rounding_q8(true, 80), 84);
    assert_eq!(cache.rounding_q8(true, 140), 84);
    assert_eq!(cache.rounding_q8(false, 140), 80);

    cache.configure(true, true);
    assert_eq!(cache.rounding_q8(true, 140), 80);
    cache.set_screen(true);
    assert_eq!(cache.rounding_q8(true, 140), 80);

    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
    cfg.width = 128;
    cfg.height = 64;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 80 };
    cfg.preset_overrides.extend([
        ("fast_filter_search".into(), "3".into()),
        ("cdef_strengths".into(), "4".into()),
        ("min_block_log2".into(), "3,3,3,4".into()),
        ("tf_frames".into(), "0".into()),
    ]);
    let sizes = cfg.plane_sizes().unwrap();
    let frames: Vec<SourceFrame> = (0..4usize)
        .map(|f| {
            let planes = core::array::from_fn(|plane| {
                let sz = sizes[plane];
                let mut out = vec![0u16; sz.width() * sz.height()];
                for y in 0..sz.height() {
                    for x in 0..sz.width() {
                        let phase = x + f * 3 + y * 2;
                        out[y * sz.width() + x] = match plane {
                            0 => (40 + ((phase * 5) % 175)) as u16,
                            1 => (48 + ((phase * 7 + y) % 150)) as u16,
                            _ => (205u16).saturating_sub(((phase * 6 + x) % 140) as u16),
                        };
                    }
                }
                out
            });
            SourceFrame::new(&cfg, f as u64, planes).unwrap()
        })
        .collect();
    cfg.threads = splot_parallel::ThreadCount::from(1);
    let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
    let stream_1t = units_1t.concat();
    assert_same_samples(&decode(&stream_1t), &recons.concat(), "stage3-chroma");
    let mut cfg_2t = cfg.clone();
    cfg_2t.threads = splot_parallel::ThreadCount::from(2);
    assert_eq!(encode_units(&cfg_2t, frames.clone()).concat(), stream_1t);

    let y_len = (cfg.width * cfg.height) as usize;
    let uv_len = y_len / 4;
    for (f, (frame, recon)) in frames.iter().zip(&recons).enumerate() {
        for (p, off) in [(1usize, y_len), (2usize, y_len + uv_len)] {
            let src = &frame.samples()[p];
            let sse: u64 = src
                .iter()
                .zip(&recon[off..off + uv_len])
                .map(|(&a, &b)| i64::from(a).abs_diff(i64::from(b)).pow(2))
                .sum();
            let mse = sse as f64 / uv_len as f64;
            assert!(mse < 30.0, "frame {f} plane {p} chroma MSE too high: {mse}");
        }
    }
}

#[test]
fn fast_md_wavefront_high_qp_1t_2t_8t_deterministic() {
    for fast_part in [0u8, 2, 3] {
        let mut cfg = fast_md_config(
            BitDepth::Eight,
            PixelFormat::Yuv420,
            Some("2"),
            fast_part,
            false,
        );
        cfg.width = 256;
        cfg.height = 256;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 128 };
        cfg.preset_overrides
            .push(("wavefront".into(), "true".into()));
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let frames = moving_frames(&cfg, 4);
        let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
        let stream_1t = units_1t.concat();
        assert_same_samples(&decode(&stream_1t), &recons.concat(), "wavefront-high-qp");
        for threads in [2usize, 8] {
            let mut cfg_nt = cfg.clone();
            cfg_nt.threads = splot_parallel::ThreadCount::from(threads);
            assert_eq!(
                encode_units(&cfg_nt, frames.clone()).concat(),
                stream_1t,
                "wavefront fast_part={fast_part} 1T vs {threads}T mismatch"
            );
        }
    }
}

#[test]
fn code_luma_multi_candidate_tcq_type_trellis_preserves_winner_last_eob() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
    cfg.width = 128;
    cfg.height = 128;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 140 };
    cfg.threads = splot_parallel::ThreadCount::from(1);
    cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "1".into()),
        ("bitrate_mini_gop_size".into(), "1".into()),
        ("tx_type_depth".into(), "1".into()),
        ("reduced_tx_set".into(), "0".into()),
        ("tx_eob_skip".into(), "0".into()),
        ("tcq_type_trellis".into(), "true".into()),
        ("tcq".into(), "true".into()),
        ("rdoq".into(), "false".into()),
        ("min_block_log2".into(), "4,4,4,6".into()),
        ("max_block_log2".into(), "6".into()),
    ]);
    let frames: Vec<SourceFrame> = (0..3)
        .map(|pts| {
            let luma: Vec<u16> = (0..128 * 128)
                .map(|idx| {
                    let x = idx % 128;
                    let y = idx / 128;
                    let edge = if (x + pts * 5) % 17 < 4 || (y + pts * 3) % 19 < 3 {
                        210
                    } else {
                        50
                    };
                    (edge + ((x * 7 + y * 11 + pts * 13) % 35)) as u16
                })
                .collect();
            let chroma = vec![128u16; 64 * 64];
            SourceFrame::new(&cfg, pts as u64, [luma, chroma.clone(), chroma]).unwrap()
        })
        .collect();
    let (units, recons) = encode_base_layer(&cfg, frames);
    assert_same_samples(
        &decode(&units.concat()),
        &recons.concat(),
        "code_luma_multi_candidate_tcq_type_trellis",
    );
}

#[test]
fn fast_me_decimated_sad_does_not_zero_skip_screen_odd_row_line() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
    cfg.width = 128;
    cfg.height = 64;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 144 };
    cfg.threads = splot_parallel::ThreadCount::from(1);
    cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "1".into()),
        ("bitrate_mini_gop_size".into(), "1".into()),
        ("palette".into(), "true".into()),
        ("fsc".into(), "true".into()),
        ("intrabc".into(), "true".into()),
        ("min_block_log2".into(), "4,4,4,4".into()),
        ("max_block_log2".into(), "4".into()),
    ]);
    let base_luma = vec![128u16; 128 * 64];
    let mut line_luma = base_luma.clone();
    for x in 0..128 {
        line_luma[17 * 128 + x] = 235;
    }
    let chroma = vec![128u16; 64 * 32];
    let frames = vec![
        SourceFrame::new(&cfg, 0, [base_luma, chroma.clone(), chroma.clone()]).unwrap(),
        SourceFrame::new(&cfg, 1, [line_luma, chroma.clone(), chroma]).unwrap(),
    ];
    let (units, recons) = encode_base_layer(&cfg, frames);
    let decoded = decode(&units.concat());
    assert_same_samples(
        &decoded,
        &recons.concat(),
        "screen_odd_row_line_decimated_sad",
    );
    let frame_bytes = 128 * 64 + 2 * 64 * 32;
    let f0_y = &decoded[..128 * 64];
    let f1_y = &decoded[frame_bytes..frame_bytes + 128 * 64];
    let max_row17_diff = (0..128)
        .map(|x| f1_y[17 * 128 + x].abs_diff(f0_y[17 * 128 + x]))
        .max()
        .unwrap_or(0);
    assert!(
        max_row17_diff >= 20,
        "1px odd-row screen line must not be zero-skipped by decimated mv_sad (diff={max_row17_diff})"
    );
}

#[test]
fn fast_md_stage3_level1_shortlist_and_compound_match() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("1"), 2, true);
    let (w, h) = (128usize, 96usize);
    cfg.width = w as u32;
    cfg.height = h as u32;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 108 };
    cfg.preset_overrides.extend([
        ("compound_candidates".into(), "4".into()),
        ("compound_types".into(), "1".into()),
        ("warp".into(), "2".into()),
        ("estimate_residual".into(), "false".into()),
    ]);
    let mut frames = Vec::with_capacity(5);
    for t in 0..5usize {
        let mut y = vec![0u16; w * h];
        for row in 0..h {
            for col in 0..w {
                let s = ((col + t * 2) * 5 + (row + t) * 7) % 180 + 32;
                y[row * w + col] = s as u16;
            }
        }
        let uv = vec![128u16; (w / 2) * (h / 2)];
        frames.push(SourceFrame::new(&cfg, t as u64, [y, uv.clone(), uv]).unwrap());
    }
    let mut cfg2 = cfg.clone();
    cfg2.threads = splot_parallel::ThreadCount::from(2);
    let (u1, r1) = encode_base_layer(&cfg, frames.clone());
    let (u2, r2) = encode_base_layer(&cfg2, frames);
    assert_eq!(u1, u2, "fast_md=1 shortlist must be deterministic 1T vs 2T");
    let decoded = decode(&u1.concat());
    assert_same_samples(&decoded, &r1.concat(), "fast_md1_shortlist_recon");
    assert_same_samples(&decoded, &r2.concat(), "fast_md1_shortlist_2t_recon");
}

#[test]
fn fast_md_level2_screen_leaf_tools_deterministic() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
    let (w, h) = (128usize, 96usize);
    cfg.width = w as u32;
    cfg.height = h as u32;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 132 };
    cfg.preset_overrides.extend([
        ("palette".into(), "true".into()),
        ("fsc".into(), "true".into()),
        ("intrabc".into(), "true".into()),
        ("intrabc_inter".into(), "true".into()),
        ("intrabc_local".into(), "true".into()),
        ("min_block_log2".into(), "3,3,3,3".into()),
    ]);
    let base = vec![240u16; w * h];
    let mut ui = base.clone();
    for r in 16..48 {
        for c in 20..88 {
            ui[r * w + c] = if (r ^ c).trailing_zeros() >= 2 {
                24
            } else {
                220
            };
        }
    }
    let mut scrolled = base.clone();
    for r in 20..52 {
        for c in 28..96 {
            scrolled[r * w + c] = if ((r - 4) ^ (c - 8)).trailing_zeros() >= 2 {
                24
            } else {
                220
            };
        }
    }
    let uv = vec![128u16; (w / 2) * (h / 2)];
    let frames = vec![
        SourceFrame::new(&cfg, 0, [base, uv.clone(), uv.clone()]).unwrap(),
        SourceFrame::new(&cfg, 1, [ui, uv.clone(), uv.clone()]).unwrap(),
        SourceFrame::new(&cfg, 2, [scrolled, uv.clone(), uv]).unwrap(),
    ];
    let mut cfg2 = cfg.clone();
    cfg2.threads = splot_parallel::ThreadCount::from(2);
    let (u1, r1) = encode_base_layer(&cfg, frames.clone());
    let (u2, _) = encode_base_layer(&cfg2, frames);
    assert_eq!(u1, u2, "fast_md=2 screen Leaf tools must match 1T vs 2T");
    let decoded = decode(&u1.concat());
    assert_same_samples(&decoded, &r1.concat(), "fast_md2_screen_leaf_tools");
}

/// With each level of `leaf_refine` the stream of each leaf search level, of
/// wavefront tiles, of a lossless sequence and of a single picture changes,
/// decodes to the encoder recon, and is the same on 1, 2 and 8 threads. Only
/// a lossless leaf has no other transform partition to refine.
#[test]
fn refined_leaves_decode_alike_on_any_thread_count() {
    type Case = (&'static str, fn(&mut Config));
    let cases: [Case; 6] = [
        ("fast_md=1", |cfg| cfg.bit_depth = BitDepth::Ten),
        ("fast_md=0", |cfg| cfg.chroma = PixelFormat::Yuv444),
        ("fast_md=2", |cfg| {
            let tree = ("fast_partition".to_owned(), "0".to_owned());
            cfg.preset_overrides.push(tree);
        }),
        ("wavefront=true", |cfg| {
            cfg.width = 264;
            cfg.tiles = TileLayout::Uniform {
                cols_log2: 1,
                rows_log2: 0,
            };
        }),
        ("lossless_inter_tx=2", |cfg| {
            cfg.chroma = PixelFormat::Yuv444;
            cfg.rate_control = RateControlMode::ConstantQp { qp: 0 };
        }),
        ("sdp=true", |cfg| cfg.single_picture = true),
    ];
    for (tool, set) in cases {
        let stream = |refine: &str, threads: usize| {
            let mut cfg = Config::new(136, 72);
            cfg.preset = Preset::new(5).unwrap();
            cfg.rate_control = RateControlMode::ConstantQp { qp: 110 };
            cfg.threads = splot_parallel::ThreadCount::from(threads);
            cfg.preset_overrides = [tool, "mini_gop_size=4", "bitrate_mini_gop_size=4", refine]
                .iter()
                .filter_map(|item| item.split_once('='))
                .map(|(field, value)| (field.to_owned(), value.to_owned()))
                .collect();
            set(&mut cfg);
            let frames = moving_frames(&cfg, if cfg.single_picture { 1 } else { 5 });
            let (units, recons) = encode_base_layer(&cfg, frames);
            (units.concat(), recons.concat())
        };
        let (plain, _) = stream("leaf_refine=false", 1);
        for refine in ["leaf_refine=true", "leaf_refine=2"] {
            let (one, recon) = stream(refine, 1);
            assert_same_samples(&decode(&one), &recon, tool);
            for threads in [2, 8] {
                assert!(
                    stream(refine, threads).0 == one,
                    "{tool}, {refine}: {threads} threads"
                );
            }
            let same = tool.starts_with("lossless") && refine == "leaf_refine=2";
            assert_eq!(plain == one, same, "{tool}, {refine}: leaves that change");
        }
    }
}

/// Frame 2 covers the left half of the texture that moves in frame 4, so only
/// a new vector into the second past reference of frame 4, frame 0, predicts
/// that half. The control covers it in frames 0 and 1 too. The frames have one
/// filter: a choice of filters helps the control, which has no match.
#[test]
fn fast_md_level2_base_frame_searches_its_second_past_reference() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
    (cfg.width, cfg.height) = (128, 128);
    cfg.preset_overrides.extend([
        ("bitrate_mini_gop_size".into(), "2".into()),
        ("mini_gop_size".into(), "2".into()),
        ("fast_me".into(), "1".into()),
        ("interp_filter_search".into(), "0".into()),
    ]);
    let texture = |pts, shift, scene| crate::lookahead::tests::frame(&cfg, pts, shift, scene);
    let covered = |pts| {
        let mut planes = texture(pts, 0, 0).samples();
        for (plane, cover) in planes.iter_mut().zip(&texture(pts, 0, 1).samples()) {
            let width = cover.len().isqrt();
            for (row, cover) in plane.chunks_mut(width).zip(cover.chunks(width)) {
                row[..width / 2].copy_from_slice(&cover[..width / 2]);
            }
        }
        SourceFrame::new(&cfg, pts, planes).unwrap()
    };
    let [uncovered, control] = [false, true].map(|hidden| {
        let open = |pts| {
            if hidden {
                covered(pts)
            } else {
                texture(pts, 0, 0)
            }
        };
        let frames = [
            open(0),
            open(1),
            covered(2),
            texture(3, 2, 0),
            texture(4, 2, 0),
        ];
        let (units, recons) = encode_base_layer(&cfg, frames);
        assert_same_samples(
            &decode(&units.concat()),
            &recons.concat(),
            "second reference",
        );
        units[3].len()
    });
    assert!(
        4 * uncovered < 3 * control,
        "{uncovered} bytes with the texture in frame 0, {control} without it"
    );
}

/// The trials of level 2 lower the cost of the streams that level 3 codes from
/// its estimates, and so does the search of the interpolation filter: on average
/// over the quantizers, since one alone can go either way by a tenth of a
/// percent. Strong noise hides the gain of the trials.
#[test]
fn trials_and_filters_lower_the_cost_of_the_stream() {
    let cost = |preset, noise, field: &str, level: &str, qp: u16| {
        let mut cfg = Config::new(192, 128);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp };
        cfg.preset_overrides = vec![(field.to_owned(), level.to_owned())];
        let frames = noisy_pan(&cfg, 2, noise);
        let source: Vec<u16> = frames.iter().flat_map(|f| f.samples().concat()).collect();
        let (units, recons) = encode_base_layer(&cfg, frames);
        let recon = recons.concat();
        assert_same_samples(&decode(&units.concat()), &recon, level);
        let squares = recon
            .iter()
            .zip(&source)
            .map(|(&a, &b)| u16::from(a).abs_diff(b));
        RdCost {
            distortion: squares.map(|d| u64::from(d) * u64::from(d)).sum(),
            rate: Bits::whole(8 * units.concat().len() as u32),
        }
        .cost(Lambda::from_qindex(qp.into(), BitDepth::Eight).unwrap())
    };
    for (preset, noise, field, on, off) in [
        (8, 12, "fast_md", "1,1,2,2", "1,1,3,3"),
        (10, 60, "interp_filter_search", "1", "0"),
    ] {
        let ratios = [90, 110, 130, 150].map(|qp| {
            let [with, without] = [on, off].map(|level| cost(preset, noise, field, level, qp));
            with as f64 / without as f64
        });
        assert!(ratios.iter().sum::<f64>() < 4.0, "{field}: {ratios:?}");
    }
}

/// Nine frames of a texture that moves by two samples a frame, with noise.
/// A texture that moves by `pan` samples per frame under new noise below `noise`.
fn noisy_pan(cfg: &Config, pan: usize, noise: u16) -> [SourceFrame; 9] {
    let mut seed = 1u32;
    core::array::from_fn(|index| {
        let pts = index as u64;
        let texture = crate::lookahead::tests::frame(cfg, pts, pan * index, 0);
        let planes = texture.samples().map(|mut plane| {
            for sample in &mut plane {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                *sample += (seed >> 16) as u16 % noise;
            }
            plane
        });
        SourceFrame::new(cfg, pts, planes).unwrap()
    })
}

/// New noise in every frame makes the mean of two references a better
/// prediction than one reference. Preset 10 has `tip` 0 and no `opfl`. Level 2
/// tries references 0 to 2, so a `NEARMV` of a later one is TIP.
#[test]
fn single_pass_codes_every_kind_of_inter_candidate() {
    for (preset, has_tip_and_optflow) in [(8, true), (9, true), (10, false)] {
        let mut cfg = Config::new(256, 192);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 106 };
        cfg.preset_overrides = ["fast_filter_search=0", "mini_gop_size=4", "tpl_pyramid=0"]
            .iter()
            .filter_map(|item| item.split_once('='))
            .map(|(field, value)| (field.to_owned(), value.to_owned()))
            .collect();
        let mut encoder = Encoder::new(cfg.clone()).unwrap();
        encoder.start_decision_trace(
            DecisionTraceRequest::new(0..9, usize::MAX, usize::MAX)
                .with_kind(DecisionKind::CommittedBlocks),
        );
        let frames = noisy_pan(&cfg, 2, 60);
        let (units, recons) = encode_base_layer(&cfg, frames.clone());
        let label = format!("preset {preset}");
        assert_same_samples(&decode(&units.concat()), &recons.concat(), &label);
        for frame in frames {
            encoder.send_frame(frame).unwrap();
        }
        encoder.flush().unwrap();
        while encoder.receive_packet().unwrap().is_some() {}
        let [mut skip, mut tip, mut compound, mut optflow] = [0; 4];
        let [mut filters, mut second_near, mut second_base] = [0; 3];
        for event in encoder.take_decision_trace().unwrap().events {
            if let DecisionEvent::Committed(node) = event
                && let CommittedData::Block(leaf) = node.data
                && let LeafPrediction::Inter(prediction) = leaf.prediction
            {
                if let InterPrediction::Compound(modes) = prediction {
                    optflow += usize::from(modes.optflow);
                    filters += usize::from(modes.filter != InterpolationFilter::EightTap);
                }
                if let InterPrediction::Single(modes) = prediction {
                    filters += usize::from(modes.filter != InterpolationFilter::EightTap);
                    let second = modes.drl == 1 && modes.ref_frame < 3;
                    let near = second && modes.ref_frame > 0 && modes.mode == InterMode::Near;
                    second_near += usize::from(near);
                    second_base += usize::from(second && modes.mode == InterMode::New);
                }
                match prediction {
                    InterPrediction::SkipMode { drl: 1 } => skip += 1,
                    InterPrediction::Single(modes) if modes.ref_frame > 2 => tip += 1,
                    InterPrediction::Compound(modes)
                        if !matches!(
                            modes.mode,
                            CompoundMode::NearNear | CompoundMode::GlobalGlobal
                        ) =>
                    {
                        compound += 1;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(
            [skip > 0, tip > 0, compound > 0, optflow > 0],
            [true, has_tip_and_optflow, true, has_tip_and_optflow],
            "preset {preset}: {skip} SKIPMODE, {tip} TIP, {compound} compound, {optflow} optical flow"
        );
        let min_check = if crate::preset::PRESETS[usize::from(preset)].interp_filter_search > 0 {
            filters.min(second_near).min(second_base)
        } else {
            second_near.min(second_base)
        };
        assert!(
            min_check > 0,
            "preset {preset}: {filters} filters, {second_near} second NEARMV, {second_base} second NEWMV base"
        );
    }
}

/// AVM reconstructs the candidates and filters of the single pass like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_single_pass_candidates_like_splot() {
    let avmdec = required_avm_decoder();
    for (preset, bit_depth) in [
        (8, BitDepth::Ten),
        (9, BitDepth::Eight),
        (10, BitDepth::Ten),
    ] {
        let mut cfg = Config::new(192, 128);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.bit_depth = bit_depth;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 140 };
        let units = encode_units(&cfg, noisy_pan(&cfg, 2, 60));
        let name = format!("single_pass_p{preset}");
        let avm = avm_decode(&avmdec, &units, (192, 128), bit_depth, &name);
        assert_same_samples(&avm, &decode(&units.concat()), &name);
    }
}

/// The coder stops at a block that is surely empty, and the stream is the one
/// that it codes without this check.
#[test]
fn blocks_without_a_level_are_found_before_the_transform() {
    use crate::fast_md::EMPTY_BLOCKS;
    for (preset, bit_depth, qp, content, qm) in [
        (8, BitDepth::Eight, 190, crate::ContentClass::Auto, 0u8),
        (9, BitDepth::Ten, 200, crate::ContentClass::Auto, 0),
        (10, BitDepth::Eight, 110, crate::ContentClass::Auto, 0),
        (10, BitDepth::Eight, 200, crate::ContentClass::Auto, 0),
        (10, BitDepth::Eight, 120, crate::ContentClass::Screen, 0),
        (9, BitDepth::Eight, 150, crate::ContentClass::Auto, 4),
    ] {
        let mut cfg = Config::new(192, 128);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.bit_depth = bit_depth;
        cfg.content_class = content;
        cfg.rate_control = RateControlMode::ConstantQp { qp };
        if qm > 0 {
            cfg.preset_overrides
                .push(("quant_matrices".into(), qm.to_string()));
        }
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let [(found, coded), (none, all)] = [true, false].map(|on| {
            EMPTY_BLOCKS.set((on, 0));
            let units = encode_units(&cfg, moving_frames(&cfg, 9));
            (EMPTY_BLOCKS.replace((true, 0)).1, units)
        });
        assert!(
            found > 0 && none == 0,
            "preset {preset} {content:?}: {found} {none}"
        );
        assert!(coded == all, "preset {preset} {content:?}");
    }
}

/// `FastZeroCache::drop_sparse_inter` drops weak deadzone inter blocks while
/// leaving exact TCQ/RDOQ decisions untouched, and `fast_md >= 2` streams with
/// noisy pans decode bit-exactly to the encoder reconstruction.
#[test]
fn sparse_inter_drop_skips_tcq_and_rdoq() {
    use crate::tile_writer::ResidualCoder as _;

    for (preset, bit_depth) in [
        (8, BitDepth::Eight),
        (9, BitDepth::Ten),
        (10, BitDepth::Eight),
    ] {
        let mut cfg = Config::new(192, 128);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.bit_depth = bit_depth;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 90 };
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let (units, recons) = encode_base_layer(&cfg, noisy_pan(&cfg, 0, 6).to_vec());
        let name = format!("sparse_tcq_p{preset}");
        assert_same_samples(&decode(&units.concat()), &recons.concat(), &name);
    }

    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(9).unwrap();
    let qp = 180u32;
    cfg.rate_control = RateControlMode::ConstantQp { qp: qp as u16 };
    let seq = crate::headers::build_encoder_sequence_header(&crate::headers::EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: splot_core::headers::sequence::BitDepthIdc::Eight,
        chroma: splot_core::headers::sequence::ChromaFormatIdc::Yuv420,
        sb_size: splot_core::headers::sequence::SuperblockSize::Block64x64,
        tools: crate::headers::EncoderToolFlags {
            tcq: true,
            ..crate::headers::EncoderToolFlags::default()
        },
    })
    .unwrap();
    let mut refs = crate::test_support::refs_for(&seq);
    let key_core = crate::headers::build_key_frame_header(
        &seq,
        qp,
        0,
        &crate::headers::FrameFilterParams::default(),
        crate::headers::KeyFrameTxParams::default(),
        &crate::headers::FrameTiles::default(),
    )
    .unwrap();
    let key_start = refs.frame_start(&key_core).unwrap();
    let key_syntax =
        crate::encoder_syntax::IntraTileSyntax::with_start(&seq, &key_core, &refs, &key_start, 0)
            .unwrap();
    let (recon, tile_end) = key_syntax.finish();
    let settled = refs
        .settled(
            key_core,
            crate::encoder_syntax::SharedRecon::new(recon.freeze()),
            &key_start,
            &[tile_end],
            &[],
        )
        .unwrap();
    refs.store(settled, Default::default()).unwrap();
    let inter_core = crate::headers::build_inter_frame_header(
        &seq,
        refs.header_view(),
        &crate::headers::InterFrameParams {
            base_q_idx: qp,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            tx: crate::headers::KeyFrameTxParams {
                allow_tcq: true,
                ..crate::headers::KeyFrameTxParams::default()
            },
            ..crate::headers::InterFrameParams::default()
        },
    )
    .unwrap();
    let mut syntax =
        crate::encoder_syntax::IntraTileSyntax::new(&seq, &inter_core.core, &refs, 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let leaf = syntax.leaf(root).unwrap();
    let pred = crate::encoder_syntax::InterPrediction::Single(crate::encoder_syntax::InterModes {
        ref_frame: 0,
        mode: crate::encoder_syntax::InterMode::Global,
        drl: 0,
        mv: crate::encoder_syntax::MotionVector::default(),
        filter: splot_recon::InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    });
    let blocks = syntax.plan_inter_leaf(&leaf, pred).unwrap();
    let (luma, chroma) = (blocks[0], blocks[1]);
    let zero_frame = SourceFrame::new(
        &cfg,
        0,
        [vec![0; 64 * 64], vec![0; 32 * 32], vec![0; 32 * 32]],
    )
    .unwrap();
    let zero_source = crate::padded_source::Source::for_tile(&zero_frame, cfg.chroma, &syntax);
    syntax.samples.set_source(&zero_source).unwrap();
    let mut res = Vec::new();
    syntax.samples.block_residual(&luma, &mut res).unwrap();
    let ref_y = (-res[0]).clamp(0, 253) as u16;
    syntax.samples.block_residual(&chroma, &mut res).unwrap();
    let ref_u = (-res[0]).clamp(0, 253) as u16;
    let source_frame = SourceFrame::new(
        &cfg,
        1,
        [
            vec![ref_y + 2; 64 * 64],
            vec![ref_u + 2; 32 * 32],
            vec![ref_u + 2; 32 * 32],
        ],
    )
    .unwrap();
    let source = crate::padded_source::Source::for_tile(&source_frame, cfg.chroma, &syntax);
    syntax.samples.set_source(&source).unwrap();
    assert!(syntax.uses_tcq(&luma));
    assert!(!syntax.uses_tcq(&chroma));
    syntax.txb_skip_cdf(&luma, false).unwrap()[0] = 32_760;
    syntax.txb_skip_cdf(&chroma, false).unwrap()[0] = 32_760;

    let lambda = crate::rd::Lambda::from_qindex(qp, BitDepth::Eight).unwrap();
    let mut rdoq_coder = crate::intra_frame::SourceResidualCoder::new(
        source.subsampling(),
        qp,
        BitDepth::Eight,
        &crate::preset::PRESETS[9],
        lambda,
    );
    let rdoq_decision = rdoq_coder.code(&mut syntax, &chroma).unwrap();
    assert!(!rdoq_decision.levels.is_empty() && rdoq_decision.levels[0] != 0);

    let mut coder = crate::intra_frame::SourceResidualCoder::new(
        source.subsampling(),
        qp,
        BitDepth::Eight,
        &crate::preset::PRESETS[9],
        lambda,
    );
    coder.fast_zero_cache.configure(true, false);

    let tcq_decision = coder.code(&mut syntax, &luma).unwrap();
    assert!(!tcq_decision.levels.is_empty() && tcq_decision.levels[0] != 0);

    let fast_deadzone = coder.code(&mut syntax, &chroma).unwrap();
    assert!(fast_deadzone.levels.is_empty());

    coder.candidate = true;
    let cand_deadzone = coder.code(&mut syntax, &chroma).unwrap();
    assert!(cand_deadzone.levels.is_empty());

    let mut cache =
        crate::fast_md::FastZeroCache::for_frame(&crate::preset::PRESETS[9], lambda, (1, 1));
    cache.configure(true, false);
    let mut coeffs = vec![0i32; 1024];
    coeffs[0] = 4;
    let mut deadzone = vec![0i32; 1024];
    deadzone[0] = 1;
    cache.set_last_eob(Some(1));
    cache.drop_sparse_inter(&syntax, &luma, &coeffs, &mut deadzone, (false, 320, 320, 8));
    assert!(deadzone.is_empty());
}

#[test]
fn beaten_trials_end_without_changing_the_stream() {
    use crate::tile_writer::BEATEN;
    for (preset, bit_depth) in [
        (0, BitDepth::Eight),
        (4, BitDepth::Eight),
        (6, BitDepth::Ten),
    ] {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.bit_depth = bit_depth;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 180 };
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let [(ended, early), (none, full)] = [true, false].map(|on| {
            BEATEN.set((on, 0));
            let units = encode_units(&cfg, moving_frames(&cfg, 2));
            (BEATEN.replace((true, 0)).1, units)
        });
        assert!(ended > 0 && none == 0, "preset {preset}: {ended} {none}");
        assert!(early == full, "preset {preset}");
    }
}

/// A page of random text in 32 shades, `step` luma levels apart, scrolled up
/// by `lines`.
fn text_page(cfg: &Config, pts: u64, lines: usize, step: u16) -> SourceFrame {
    let shade = |mixed: u32| 235 - (mixed >> 27) as u16 * step;
    text_rows(cfg, pts, lines, usize::MAX, shade)
}

/// The first `rows` luma rows of a page of random text on a blank page.
fn text_rows(
    cfg: &Config,
    pts: u64,
    lines: usize,
    rows: usize,
    shade: impl Fn(u32) -> u16,
) -> SourceFrame {
    let sizes = cfg.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let (width, height) = (sizes[plane].width(), sizes[plane].height());
        let sample = |at: usize| {
            let (x, y) = (at % width, at / width + lines);
            let mixed = ((x + y * width) as u32).wrapping_mul(0x9E37_79B1);
            let mixed = (mixed ^ mixed >> 15).wrapping_mul(0x85EB_CA77);
            if plane > 0 {
                128
            } else if at / width < rows && x % 8 < 6 && y % 12 < 8 && mixed >> 8 & 1 == 0 {
                shade(mixed)
            } else {
                235
            }
        };
        (0..width * height).map(sample).collect()
    });
    SourceFrame::new(cfg, pts, planes).unwrap()
}

/// A page that starts to scroll by whole samples copies its text from the
/// frames before and after it at p10: the 50 new lines of 192 are the only
/// text that the inter frames code.
#[test]
fn p10_scrolled_text_codes_its_new_lines_only() {
    let mut cfg = Config::new(256, 192);
    cfg.preset = Preset::new(10).unwrap();
    cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
    let pages = [0, 0, 0, 0, 10, 20, 30, 40, 50];
    let frames = pages
        .iter()
        .zip(0..)
        .map(|(&top, pts)| text_page(&cfg, pts, top, 6));
    let sizes: Vec<usize> = encode_units(&cfg, frames).iter().map(Vec::len).collect();
    let inter: usize = sizes[1..].iter().sum();
    assert!(2 * inter < sizes[0], "{sizes:?}");
}

/// Half a page of text that appears after 20 still frames costs about half a key frame
/// of the whole page. Its blocks get the intra tools although those of the references
/// had no use for them.
#[test]
fn new_text_on_a_still_page_gets_the_intra_tools() {
    for preset in [7, 8, 10] {
        let mut cfg = Config::new(192, 128);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.content_class = crate::ContentClass::Screen;
        cfg.scene_cut = false;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
        let page = |pts, rows| text_rows(&cfg, pts, 0, rows, |_| 40);
        let key = encode_units(&cfg, [page(0, 128)])[0].len();
        let frames = (0..24).map(|pts| page(pts, if pts < 20 { 64 } else { 128 }));
        let units = encode_units(&cfg, frames);
        let inter = units[1..].iter().map(Vec::len).max().unwrap();
        assert!(5 * inter < 3 * key, "p{preset}: {inter} bytes, a key {key}");
    }
}

/// The single pass of p10 keeps the samples of shaded text on a key frame with
/// about the bytes and the error of the search of p9. A DCT, or a palette
/// without a residual, needs up to 35% more bytes with three times the error.
#[test]
fn p10_key_frame_keeps_shaded_text_like_the_search_of_p9() {
    for step in [2, 4, 6] {
        let [searched, single_pass] = [9, 10].map(|preset| {
            let mut cfg = Config::new(256, 192);
            cfg.preset = Preset::new(preset).unwrap();
            cfg.rate_control = RateControlMode::ConstantQp { qp: 60 };
            let page = text_page(&cfg, 0, 0, step);
            let luma = page.samples()[0].clone();
            let (units, recon) = encode_base_layer(&cfg, [page]);
            let pairs = luma.iter().zip(&recon[0]);
            let error: u64 = pairs
                .map(|(&a, &b)| u64::from(a.abs_diff(b.into())).pow(2))
                .sum();
            (units.concat().len(), error)
        });
        assert!(
            10 * single_pass.0 <= 11 * searched.0 && single_pass.1 <= 2 * searched.1,
            "step {step}: {single_pass:?} {searched:?}"
        );
    }
}

#[test]
fn a_trial_merges_only_while_the_memo_has_what_it_read() {
    use crate::encoder_syntax::{Ist, TxType};
    use crate::tx_choice::TypeMemo;

    let (dct, idtx) = ((TxType::DctDct, Ist::OFF), (TxType::Idtx, Ist::OFF));
    let mut memo = TypeMemo::default();
    memo.insert(1, dct).unwrap();
    let [mut first, mut second, mut third] = [(); 3].map(|()| memo.for_trials());
    let known = |trial: &mut TypeMemo, key| trial.get(key).unwrap();
    assert_eq!([1, 2].map(|key| known(&mut first, key)), [Some(dct), None]);
    first.insert(2, idtx).unwrap();
    assert_eq!(known(&mut first, 2), Some(idtx));
    assert_eq!(known(&mut second, 2), None);
    assert_eq!(known(&mut third, 1), Some(dct));
    third.insert(3, dct).unwrap();
    assert!(memo.insert(4, dct).is_err(), "trials still read the memo");
    let [first, second, third] = [first, second, third].map(|mut trial| trial.take_log());
    assert!(memo.merge(&first, true).unwrap());
    assert!(
        !memo.merge(&second, true).unwrap(),
        "a miss that is now a hit"
    );
    assert!(memo.merge(&third, true).unwrap());
    assert_eq!(
        [1, 2, 3].map(|key| known(&mut memo, key)),
        [dct, idtx, dct].map(Some)
    );
}

#[test]
fn tx_eob_skip_thresholds_and_plan_guard() {
    use crate::encoder_syntax::TxType;
    use crate::preset::PRESETS;
    use crate::tx_choice::{plan_luma_types, tx_eob_skip_accepts};

    assert!(!tx_eob_skip_accepts(0, 0));
    assert!(!tx_eob_skip_accepts(0, 1));
    assert!(tx_eob_skip_accepts(1, 0));
    assert!(!tx_eob_skip_accepts(1, 1));
    assert!(!tx_eob_skip_accepts(1, 2));
    assert!(tx_eob_skip_accepts(2, 0));
    assert!(tx_eob_skip_accepts(2, 1));
    assert!(!tx_eob_skip_accepts(2, 2));
    assert!(tx_eob_skip_accepts(3, 1));
    assert!(!tx_eob_skip_accepts(3, 2));

    let (mut params, context) = (PRESETS[6], PresetContext::default());
    let offered = [TxType::AdstAdst, TxType::DctDct, TxType::FlipadstDct];
    assert!(!plan_luma_types((&params, context), &offered, false, false).can_eob_skip());

    params.tx_eob_skip = 1;
    assert!(plan_luma_types((&params, context), &offered, false, false).can_eob_skip());
    assert!(!plan_luma_types((&params, context), &[TxType::DctDct], false, false).can_eob_skip());
    assert!(
        !plan_luma_types(
            (&params, context),
            &[TxType::AdstAdst, TxType::Idtx],
            false,
            false
        )
        .can_eob_skip()
    );
}

#[test]
fn tcq_empty_energy_guard_prevents_false_suppression() {
    use crate::encoder_syntax::{
        EncoderReferences, IntraModes, IntraTileSyntax, TransformBlock, tx_log2,
    };
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use crate::kernels::Quantizer;
    use crate::tile_writer::coeffs::eob;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(10).unwrap();
    let qp = 140u32;
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            tcq: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let core = build_key_frame_header(
        &seq,
        qp,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams {
            allow_tcq: true,
            ..KeyFrameTxParams::default()
        },
        &FrameTiles::default(),
    )
    .unwrap();
    let refs = EncoderReferences::new(&seq).unwrap();
    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let mut node = root;
    for part in [
        crate::encoder_syntax::Partition::Horz,
        crate::encoder_syntax::Partition::Vert,
        crate::encoder_syntax::Partition::Horz,
        crate::encoder_syntax::Partition::Vert,
    ] {
        node = syntax.children(node, part).unwrap()[0];
    }
    let leaf = syntax.leaf(node).unwrap();
    let luma: TransformBlock = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap()[0];
    assert!(syntax.uses_tcq(&luma));

    let (log2_w, log2_h) = tx_log2(luma.tx_size).unwrap();
    let area = 1usize << (log2_w + log2_h);
    assert_eq!(area, 256);
    let q2 = splot_recon::ac_quantizer(
        splot_recon::PlaneId::Y,
        qp,
        syntax.quantizer_deltas(),
        BitDepth::Eight,
    );
    let dq_denom = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
    let lambda = Lambda::from_qindex(qp, BitDepth::Eight).unwrap();
    let mut cache =
        crate::fast_md::FastZeroCache::for_frame(&crate::preset::PRESETS[9], lambda, (1, 1));
    cache.configure(true, false);
    let rounding = cache.rounding_q8(false, qp);
    let scalar_limit = Quantizer::empty_energy(q2, dq_denom, rounding);
    let tcq_limit = cache.empty_energy_tcq(q2, area, lambda.sse_per_bit_q16());
    assert!(
        (tcq_limit as f32) < scalar_limit,
        "tcq_limit={tcq_limit} scalar_limit={scalar_limit}"
    );

    let zero_src = SourceFrame::new(
        &cfg,
        0,
        [vec![0; 64 * 64], vec![0; 32 * 32], vec![0; 32 * 32]],
    )
    .unwrap();
    let zero_tile = crate::padded_source::Source::for_tile(&zero_src, cfg.chroma, &syntax);
    syntax.samples.set_source(&zero_tile).unwrap();
    let mut pred = Vec::new();
    syntax.samples.block_residual(&luma, &mut pred).unwrap();
    let base_y = (-pred[0]).clamp(0, 253) as u16;

    let mut y = vec![base_y; 64 * 64];
    for row in 0..16 {
        for col in 0..16 {
            y[row * 64 + col] = base_y + if row < 3 { 2 } else { 1 };
        }
    }
    let test_src = SourceFrame::new(&cfg, 1, [y, vec![128; 32 * 32], vec![128; 32 * 32]]).unwrap();
    let test_tile = crate::padded_source::Source::for_tile(&test_src, cfg.chroma, &syntax);
    syntax.samples.set_source(&test_tile).unwrap();
    syntax.txb_skip_cdf(&luma, false).unwrap()[0] = 32_760;

    let mut coder = crate::intra_frame::SourceResidualCoder::new(
        test_tile.subsampling(),
        qp,
        BitDepth::Eight,
        &crate::preset::PRESETS[9],
        lambda,
    );
    coder.fast_zero_cache.configure(true, false);
    coder.start_block(&mut syntax, &luma).unwrap();
    let energy: f32 = coder.block.as_ref().unwrap().0.residual[..area]
        .iter()
        .map(|&v| (v as f32) * (v as f32))
        .sum();
    assert!(
        energy >= tcq_limit as f32 && energy < scalar_limit,
        "energy={energy} tcq_limit={tcq_limit} scalar_limit={scalar_limit}"
    );
    assert!(
        !coder.block.as_ref().unwrap().0.empty,
        "TCQ block between tcq_limit and scalar_limit must not be marked empty"
    );

    let d = coder.code_type(&mut syntax, &luma).unwrap();
    let d_eob = eob(syntax.samples.backend(), &luma, &d.levels).unwrap();
    assert!(d_eob > 0, "trellis_into must produce eob > 0");
    let coded_cost = coder
        .luma_cost(
            &mut syntax,
            &luma,
            (&d.levels, Some(d_eob)),
            (u128::MAX, None),
        )
        .unwrap()
        .unwrap();
    coder.coded = None;
    let zero_cost = coder
        .luma_cost(&mut syntax, &luma, (&[], Some(0)), (u128::MAX, None))
        .unwrap()
        .unwrap();
    assert!(
        coded_cost < zero_cost,
        "coded_cost={coded_cost} zero_cost={zero_cost}"
    );

    coder.fast_zero_cache.set_screen(true);
    let zero_only = SourceFrame::new(
        &cfg,
        2,
        [
            vec![base_y; 64 * 64],
            vec![128; 32 * 32],
            vec![128; 32 * 32],
        ],
    )
    .unwrap();
    let zero_only_tile = crate::padded_source::Source::for_tile(&zero_only, cfg.chroma, &syntax);
    syntax.samples.set_source(&zero_only_tile).unwrap();
    coder.start_block(&mut syntax, &luma).unwrap();
    assert!(
        !coder.block.as_ref().unwrap().0.empty,
        "screen_rdoq guard must keep intra block non-empty"
    );
}

#[test]
fn post_tcq_scalar_winner_falls_back_to_dct_or_zero() {
    use crate::encoder_syntax::{
        InterMode, InterModes, InterPrediction, IntraTileSyntax, Ist, ReconFrame, TxType,
    };
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header,
    };
    use crate::tile_writer::coeffs::eob;
    use crate::tx_choice::codes_type;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(4).unwrap();
    cfg.preset_overrides = vec![
        ("tcq".to_owned(), "true".to_owned()),
        ("tcq_type_trellis".to_owned(), "false".to_owned()),
        ("rdoq".to_owned(), "false".to_owned()),
        ("tx_type_depth".to_owned(), "7".to_owned()),
        ("tx_type_model_keep".to_owned(), "0".to_owned()),
        ("reduced_tx_set".to_owned(), "0".to_owned()),
        ("tx_eob_skip".to_owned(), "0".to_owned()),
        ("inter_ist_trials".to_owned(), "1".to_owned()),
    ];
    let resolved = cfg.resolve().unwrap();
    let preset = &resolved.normal.params;

    let qp = 190u32;
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            tcq: true,
            inter_ist: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let mut refs = crate::test_support::refs_for(&seq);
    let ref_core = crate::headers::build_key_frame_header(
        &seq,
        qp,
        0,
        &crate::headers::FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let key_start = refs.frame_start(&ref_core).unwrap();
    let key_syntax = IntraTileSyntax::with_start(&seq, &ref_core, &refs, &key_start, 0).unwrap();
    let (_, tile_end) = key_syntax.finish();
    let recon = ReconFrame::of_words(
        BitDepth::Eight,
        PixelFormat::Yuv420,
        64,
        [vec![128; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
    );
    let settled = refs
        .settled(
            ref_core,
            crate::encoder_syntax::SharedRecon::new(recon),
            &key_start,
            &[tile_end],
            &[],
        )
        .unwrap();
    refs.store(settled, Default::default()).unwrap();
    let inter_core = crate::headers::build_inter_frame_header(
        &seq,
        refs.header_view(),
        &crate::headers::InterFrameParams {
            base_q_idx: qp,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            tx: KeyFrameTxParams {
                allow_tcq: true,
                reduced_tx_set: 0,
                ..KeyFrameTxParams::default()
            },
            ..crate::headers::InterFrameParams::default()
        },
    )
    .unwrap();
    let mut syntax = IntraTileSyntax::new(&seq, &inter_core.core, &refs, 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let mut node = root;
    for part in [
        crate::encoder_syntax::Partition::Horz,
        crate::encoder_syntax::Partition::Vert,
        crate::encoder_syntax::Partition::Horz,
        crate::encoder_syntax::Partition::Vert,
        crate::encoder_syntax::Partition::Horz,
        crate::encoder_syntax::Partition::Vert,
    ] {
        node = syntax.children(node, part).unwrap()[0];
    }
    let leaf = syntax.leaf(node).unwrap();
    let pred = InterPrediction::Single(InterModes {
        ref_frame: 0,
        mode: InterMode::Global,
        drl: 0,
        mv: crate::encoder_syntax::MotionVector::default(),
        filter: InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    });
    let luma = syntax.plan_inter_leaf(&leaf, pred).unwrap()[0];
    let offered = syntax.allowed_luma_tx_types(&luma).unwrap();
    let lambda = Lambda::from_qindex(qp, BitDepth::Eight).unwrap();
    let mut coder =
        crate::intra_frame::SourceResidualCoder::new((1, 1), qp, BitDepth::Eight, preset, lambda);

    let mut found_fallback = false;
    for amp in (4i32..=60).step_by(2) {
        let mut y = vec![128u16; 64 * 64];
        for row in 0..8 {
            for col in 0..8 {
                let d = if row >= 5 && col >= 5 {
                    amp
                } else if row < 3 && col < 3 {
                    -amp
                } else {
                    0
                };
                y[row * 64 + col] = (128 + d).clamp(0, 255) as u16;
            }
        }
        let src = SourceFrame::new(
            &cfg,
            amp as u64,
            [y, vec![128; 32 * 32], vec![128; 32 * 32]],
        )
        .unwrap();
        let tile = crate::padded_source::Source::for_tile(&src, cfg.chroma, &syntax);
        syntax.samples.set_source(&tile).unwrap();

        coder.scalar = true;
        let scalar_dec = coder.choose_luma(&mut syntax, &luma, &offered).unwrap();
        coder.scalar = false;
        let decision = coder.choose_luma(&mut syntax, &luma, &offered).unwrap();
        let final_tx = crate::encoder_syntax::TransformBlock {
            tx_type: decision.tx_type,
            ist: decision.ist,
            ..luma
        };
        let dec_eob = eob(syntax.samples.backend(), &final_tx, &decision.levels).unwrap();
        assert!(
            codes_type(&mut syntax, &final_tx, dec_eob).unwrap(),
            "amp={amp}: chosen {:?} {:?} at eob={dec_eob} must be legal",
            decision.tx_type,
            decision.ist
        );
        if (scalar_dec.tx_type != TxType::DctDct || scalar_dec.ist != Ist::OFF)
            && decision.tx_type == TxType::DctDct
            && decision.ist == Ist::OFF
            && dec_eob > 0
        {
            found_fallback = true;
        }
    }
    assert!(found_fallback);

    cfg.rate_control = RateControlMode::ConstantQp { qp: 160 };
    let frames = moving_frames(&cfg, 3);
    let (units, recons) = encode_base_layer(&cfg, frames);
    assert_same_samples(
        &decode(&units.concat()),
        &recons.concat(),
        "post_tcq_fallback",
    );
}

#[test]
fn reduced_tx_part_set_roundtrip_decodes_to_recon() {
    let mut cfg = Config::new(72, 48);
    cfg.preset = Preset::new(6).unwrap();
    cfg.preset_overrides = vec![
        ("reduced_tx_part_set".to_owned(), "true".to_owned()),
        ("tx_partition_search".to_owned(), "true".to_owned()),
    ];
    cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
    let frames = moving_frames(&cfg, 3);
    let (units, recons) = encode_base_layer(&cfg, frames);
    assert_same_samples(
        &decode(&units.concat()),
        &recons.concat(),
        "reduced_tx_part_set",
    );
}

#[test]
fn parseval_luma_cost_bound_never_falsely_prunes() {
    use crate::encoder_syntax::{
        InterMode, InterModes, InterPrediction, IntraTileSyntax, Partition, ReconFrame,
        SharedRecon, TransformBlock, TxType,
    };
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameTiles, InterFrameParams, KeyFrameTxParams,
        build_encoder_sequence_header, build_inter_frame_header, build_key_frame_header,
    };
    use crate::tile_writer::coeffs::eob;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
    use splot_recon::InterpolationFilter;

    for use_ddt in [false, true] {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(5).unwrap();
        let resolved = cfg.resolve().unwrap();
        let preset = &resolved.normal.params;
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                tcq: true,
                inter_ddt: use_ddt,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let mut refs = crate::test_support::refs_for(&seq);
        let key = build_key_frame_header(
            &seq,
            120,
            0,
            &crate::headers::FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: splot_core::headers::frame::TxMode::Select,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let key_start = refs.frame_start(&key).unwrap();
        let key_syntax = IntraTileSyntax::with_start(&seq, &key, &refs, &key_start, 0).unwrap();
        let (_, tile_end) = key_syntax.finish();
        let recon = ReconFrame::of_words(
            BitDepth::Eight,
            PixelFormat::Yuv420,
            64,
            [vec![128; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
        );
        let settled = refs
            .settled(key, SharedRecon::new(recon), &key_start, &[tile_end], &[])
            .unwrap();
        refs.store(settled, Default::default()).unwrap();
        let inter = build_inter_frame_header(
            &seq,
            refs.header_view(),
            &InterFrameParams {
                base_q_idx: 120,
                order_hint: 1,
                refresh_frame_flags: 1 << 1,
                show_frame: true,
                tx: KeyFrameTxParams {
                    allow_tcq: true,
                    reduced_tx_set: 0,
                    ..KeyFrameTxParams::default()
                },
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &inter.core, &refs, 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        let mut node = root;
        for part in [
            Partition::Horz,
            Partition::Vert,
            Partition::Horz,
            Partition::Vert,
            Partition::Horz,
            Partition::Vert,
        ] {
            node = syntax.children(node, part).unwrap()[0];
        }
        let leaf = syntax.leaf(node).unwrap();
        let pred = InterPrediction::Single(InterModes {
            ref_frame: 0,
            mode: InterMode::Global,
            drl: 0,
            mv: crate::encoder_syntax::MotionVector::default(),
            filter: InterpolationFilter::EightTap,
            precision: None,
            amvd: false,
            interintra: None,
            bawp: None,
        });
        let base_tx = syntax.plan_inter_leaf(&leaf, pred).unwrap()[0];
        let qp = 120u32;
        let lambda = Lambda::from_qindex(qp, BitDepth::Eight).unwrap();
        let mut coder = crate::intra_frame::SourceResidualCoder::new(
            (1, 1),
            qp,
            BitDepth::Eight,
            preset,
            lambda,
        );
        let mut y = vec![128u16; 64 * 64];
        for r in 0..8 {
            for c in 0..8 {
                let d = ((r as i32 * 13 - c as i32 * 9) % 45) - 20;
                y[r * 64 + c] = (128 + d) as u16;
            }
        }
        let src = SourceFrame::new(&cfg, 1, [y, vec![128; 32 * 32], vec![128; 32 * 32]]).unwrap();
        let tile = crate::padded_source::Source::for_tile(&src, cfg.chroma, &syntax);
        syntax.samples.set_source(&tile).unwrap();
        let whole = syntax.samples.whole_sse(&base_tx).unwrap();
        coder.start_block(&mut syntax, &base_tx).unwrap();
        for tx_type in [
            TxType::DctDct,
            TxType::AdstAdst,
            TxType::Idtx,
            TxType::FlipadstAdst,
        ] {
            let tx = TransformBlock { tx_type, ..base_tx };
            let decision = coder.code_type(&mut syntax, &tx).unwrap();
            let last = coder.fast_zero_cache.take_last_eob();
            let eob_val = eob(syntax.samples.backend(), &tx, &decision.levels).unwrap();
            let exact = coder
                .luma_cost(
                    &mut syntax,
                    &tx,
                    (&decision.levels, last.or(Some(eob_val))),
                    (u128::MAX, None),
                )
                .unwrap()
                .unwrap();
            let bounded = coder
                .luma_cost(
                    &mut syntax,
                    &tx,
                    (&decision.levels, Some(eob_val)),
                    (exact + 1, whole),
                )
                .unwrap();
            assert_eq!(
                bounded,
                Some(exact),
                "use_ddt={use_ddt} tx_type={tx_type:?}"
            );
        }
    }
}

#[test]
fn model_ranking_top3_recall_on_mixed_blocks() {
    use crate::encoder_syntax::{
        InterMode, InterModes, InterPrediction, IntraTileSyntax, Partition, ReconFrame,
        SharedRecon, TransformBlock, TxType,
    };
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameTiles, InterFrameParams, KeyFrameTxParams,
        build_encoder_sequence_header, build_inter_frame_header, build_key_frame_header,
    };
    use crate::tile_writer::coeffs::eob;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
    use splot_recon::InterpolationFilter;

    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(5).unwrap();
    let resolved = cfg.resolve().unwrap();
    let preset = &resolved.normal.params;

    let mut hits = 0usize;
    let mut total = 0usize;
    for (tcq, use_ddt) in [(true, true), (true, false), (false, false)] {
        for qp in [96u32, 160, 224] {
            let seq = build_encoder_sequence_header(&EncoderStreamParams {
                width: 64,
                height: 64,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Yuv420,
                sb_size: SuperblockSize::Block64x64,
                tools: EncoderToolFlags {
                    tcq,
                    inter_ddt: use_ddt,
                    ..EncoderToolFlags::default()
                },
            })
            .unwrap();
            let mut refs = crate::test_support::refs_for(&seq);
            let key = build_key_frame_header(
                &seq,
                qp,
                0,
                &crate::headers::FrameFilterParams::default(),
                KeyFrameTxParams::default(),
                &FrameTiles::default(),
            )
            .unwrap();
            let key_start = refs.frame_start(&key).unwrap();
            let key_syntax = IntraTileSyntax::with_start(&seq, &key, &refs, &key_start, 0).unwrap();
            let (_, tile_end) = key_syntax.finish();
            let recon = ReconFrame::of_words(
                BitDepth::Eight,
                PixelFormat::Yuv420,
                64,
                [vec![128; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
            );
            let settled = refs
                .settled(key, SharedRecon::new(recon), &key_start, &[tile_end], &[])
                .unwrap();
            refs.store(settled, Default::default()).unwrap();
            let inter = build_inter_frame_header(
                &seq,
                refs.header_view(),
                &InterFrameParams {
                    base_q_idx: qp,
                    order_hint: 1,
                    refresh_frame_flags: 1 << 1,
                    show_frame: true,
                    tx: KeyFrameTxParams {
                        allow_tcq: tcq,
                        reduced_tx_set: 0,
                        ..KeyFrameTxParams::default()
                    },
                    ..InterFrameParams::default()
                },
            )
            .unwrap();
            let mut syntax = IntraTileSyntax::new(&seq, &inter.core, &refs, 0).unwrap();
            let root = syntax.superblock_root(0, 0);
            syntax.begin_superblock(root);
            let mut node = root;
            for part in [
                Partition::Horz,
                Partition::Vert,
                Partition::Horz,
                Partition::Vert,
                Partition::Horz,
                Partition::Vert,
            ] {
                node = syntax.children(node, part).unwrap()[0];
            }
            let leaf = syntax.leaf(node).unwrap();
            let pred = InterPrediction::Single(InterModes {
                ref_frame: 0,
                mode: InterMode::Global,
                drl: 0,
                mv: crate::encoder_syntax::MotionVector::default(),
                filter: InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            });
            let base_tx = syntax.plan_inter_leaf(&leaf, pred).unwrap()[0];
            let offered = syntax.allowed_luma_tx_types(&base_tx).unwrap();
            let lambda = Lambda::from_qindex(qp, BitDepth::Eight).unwrap();
            let mut coder = crate::intra_frame::SourceResidualCoder::new(
                (1, 1),
                qp,
                BitDepth::Eight,
                preset,
                lambda,
            );
            coder.scalar = !tcq;
            for pat in 0..8 {
                let mut y = vec![128u16; 64 * 64];
                for r in 0..8 {
                    for c in 0..8 {
                        let d = match pat {
                            0 => r as i32 * 5 - 16,
                            1 => c as i32 * 6 - 18,
                            2 => (7 - r as i32) * 5 - 16,
                            3 => (7 - c as i32) * 6 - 18,
                            4 => {
                                if r == 3 || c == 4 {
                                    40
                                } else {
                                    -8
                                }
                            }
                            5 => {
                                if (r + c) % 3 == 0 {
                                    30
                                } else {
                                    -10
                                }
                            }
                            6 => ((r * 7 + c * 11) % 32) as i32 - 16,
                            _ => (r as i32 - 3) * (c as i32 - 3) * 3,
                        };
                        y[r * 64 + c] = (128 + d) as u16;
                    }
                }
                let src = SourceFrame::new(
                    &cfg,
                    pat as u64 + 1,
                    [y, vec![128; 32 * 32], vec![128; 32 * 32]],
                )
                .unwrap();
                let tile = crate::padded_source::Source::for_tile(&src, cfg.chroma, &syntax);
                syntax.samples.set_source(&tile).unwrap();
                coder.start_block(&mut syntax, &base_tx).unwrap();
                let ranked = coder
                    .model_ranking(&mut syntax, &base_tx, &offered)
                    .unwrap();
                let mut best: Option<(u128, TxType)> = None;
                for &tx_type in &*offered {
                    let tx = TransformBlock { tx_type, ..base_tx };
                    let d = coder.code_type(&mut syntax, &tx).unwrap();
                    let last = coder.fast_zero_cache.take_last_eob();
                    let e = eob(syntax.samples.backend(), &tx, &d.levels).unwrap();
                    if let Some(cost) = coder
                        .luma_cost(
                            &mut syntax,
                            &tx,
                            (&d.levels, last.or(Some(e))),
                            (u128::MAX, None),
                        )
                        .unwrap()
                        && best.is_none_or(|(b, _)| cost < b)
                    {
                        best = Some((cost, tx_type));
                    }
                }
                if let Some((_, win)) = best {
                    total += 1;
                    if ranked.iter().take(3).any(|&(_, i)| offered[i] == win) {
                        hits += 1;
                    }
                }
            }
        }
    }
    assert!(total >= 50);
    assert!(hits * 100 >= total * 98, "top-3 recall {hits}/{total}");
}

fn inter_mc_test_setup(
    recon_planes: [Vec<u16>; 3],
    src_planes: [Vec<u16>; 3],
) -> (
    splot_core::headers::sequence::SequenceHeader,
    crate::encoder_syntax::EncoderReferences,
    crate::headers::EncodedFrameHeader,
    SourceFrame,
    crate::encoder_syntax::InterPrediction,
) {
    use crate::encoder_syntax::{
        InterMode, InterModes, InterPrediction, IntraTileSyntax, ReconFrame, SharedRecon,
    };
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, InterFrameParams,
        KeyFrameTxParams, build_encoder_sequence_header, build_inter_frame_header,
        build_key_frame_header,
    };
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
    use splot_recon::InterpolationFilter;

    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags::default(),
    })
    .unwrap();
    let mut refs = crate::test_support::refs_for(&seq);
    let key = build_key_frame_header(
        &seq,
        120,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let key_start = refs.frame_start(&key).unwrap();
    let (_, tile_end) = IntraTileSyntax::with_start(&seq, &key, &refs, &key_start, 0)
        .unwrap()
        .finish();
    let recon = ReconFrame::of_words(BitDepth::Eight, PixelFormat::Yuv420, 64, recon_planes);
    let settled = refs
        .settled(key, SharedRecon::new(recon), &key_start, &[tile_end], &[])
        .unwrap();
    refs.store(settled, Default::default()).unwrap();
    let tx = KeyFrameTxParams {
        tx_mode: splot_core::headers::frame::TxMode::Select,
        ..KeyFrameTxParams::default()
    };
    let inter = build_inter_frame_header(
        &seq,
        refs.header_view(),
        &InterFrameParams {
            base_q_idx: 120,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            tx,
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let src = SourceFrame::new(&Config::new(64, 64), 1, src_planes).unwrap();
    let pred = InterPrediction::Single(InterModes {
        ref_frame: 0,
        mode: InterMode::Global,
        drl: 0,
        mv: crate::encoder_syntax::MotionVector::default(),
        filter: InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    });
    (seq, refs, inter, src, pred)
}

#[test]
fn inter_mc_cache_reuses_single_prediction_across_tx_partitions() {
    use crate::encoder_syntax::{IntraTileSyntax, Partition, TxPartition};

    let mut src_y = vec![128u16; 64 * 64];
    for r in 0..32 {
        for c in 0..32 {
            src_y[r * 64 + c] = if r < 16 { 180 } else { 90 };
        }
    }
    let (seq, refs, inter, src, pred) = inter_mc_test_setup(
        [vec![128; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
        [src_y, vec![128; 32 * 32], vec![128; 32 * 32]],
    );
    let mut syntax = IntraTileSyntax::new(&seq, &inter.core, &refs, 0).unwrap();
    let tile = crate::padded_source::Source::for_tile(&src, PixelFormat::Yuv420, &syntax);
    syntax.samples.set_source(&tile).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let node_32x16 = syntax.children(root, Partition::Horz).unwrap()[0];
    let node_32x32 = syntax.children(node_32x16, Partition::Vert).unwrap()[0];
    let leaf = syntax.leaf(node_32x32).unwrap();
    let choice = crate::tile_writer::LeafChoice::inter(pred);
    let start = syntax.snapshot(node_32x32).unwrap();
    let parts = syntax.luma_tx_partitions(&leaf).unwrap();
    assert!(parts.len() >= 4);
    syntax.reset_inter_mc_predict_count();
    let mut blocks = Vec::new();
    syntax
        .plan_inter_leaf_into(&leaf, pred, TxPartition::None, &mut blocks)
        .unwrap();
    assert_eq!(syntax.inter_mc_predict_count(), 1);
    syntax.restore(&start).unwrap();
    let mut residual = Vec::new();
    assert!(
        crate::tx_partition::choice_luma_residual(&mut syntax, &leaf, choice, &mut residual)
            .unwrap()
    );
    assert_eq!(syntax.inter_mc_predict_count(), 1);
    for part in parts {
        syntax.restore(&start).unwrap();
        syntax
            .plan_inter_leaf_into(&leaf, pred, part, &mut blocks)
            .unwrap();
        assert_eq!(syntax.inter_mc_predict_count(), 1, "part={part:?}");
    }
    syntax.restore(&start).unwrap();
    syntax
        .plan_inter_leaf_into(&leaf, pred, TxPartition::Split, &mut blocks)
        .unwrap();
    assert_eq!(syntax.inter_mc_predict_count(), 1);
}

#[test]
fn tx_partition_conformance_across_rect_and_64pt_blocks() {
    use crate::encoder_syntax::{IntraTileSyntax, Partition};
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    for reduced in [false, true] {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 128,
            height: 128,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                reduced_tx_part_set: reduced,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let refs = crate::test_support::refs_for(&seq);
        let key = build_key_frame_header(
            &seq,
            120,
            0,
            &crate::headers::FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: splot_core::headers::frame::TxMode::Select,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let key_start = refs.frame_start(&key).unwrap();
        let syntax = IntraTileSyntax::with_start(&seq, &key, &refs, &key_start, 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        let shape_nodes = [
            ("64x64", vec![]),
            ("64x16", vec![Partition::Horz, Partition::Horz]),
            ("16x64", vec![Partition::Vert, Partition::Vert]),
            (
                "32x4",
                vec![
                    Partition::Horz,
                    Partition::Vert,
                    Partition::Horz,
                    Partition::Horz,
                    Partition::Horz,
                ],
            ),
            (
                "4x32",
                vec![
                    Partition::Vert,
                    Partition::Horz,
                    Partition::Vert,
                    Partition::Vert,
                    Partition::Vert,
                ],
            ),
            (
                "16x4",
                vec![
                    Partition::Horz,
                    Partition::Vert,
                    Partition::Vert,
                    Partition::Horz,
                    Partition::Horz,
                ],
            ),
            (
                "4x16",
                vec![
                    Partition::Horz,
                    Partition::Vert,
                    Partition::Horz,
                    Partition::Vert,
                    Partition::Vert,
                ],
            ),
            (
                "8x8",
                vec![
                    Partition::Horz,
                    Partition::Vert,
                    Partition::Horz,
                    Partition::Vert,
                    Partition::Horz,
                    Partition::Vert,
                ],
            ),
        ];
        for (name, path) in shape_nodes {
            let mut node = root;
            for part in path {
                node = syntax.children(node, part).unwrap()[0];
            }
            let leaf = syntax.leaf(node).unwrap();
            let (w, h) = leaf.dimensions().unwrap();
            let allowed = syntax.luma_tx_partitions(&leaf).unwrap();
            assert!(!allowed.is_empty(), "{name}");
            let mut res = vec![0i32; w * h];
            for r in 0..h {
                for c in 0..w {
                    res[r * w + c] = if r < h / 2 && c < w / 2 { 50 } else { -10 };
                }
            }
            let costs = vec![256u32; allowed.len()];
            let ranked = crate::tx_partition::rank_tx_partitions(
                (&res, w, (w, h)),
                &allowed,
                &costs,
                300 << 16,
                2,
            );
            assert!(!ranked.is_empty(), "{name}");
            if reduced {
                assert!(!allowed.contains(&crate::encoder_syntax::TxPartition::Horz5));
                assert!(!allowed.contains(&crate::encoder_syntax::TxPartition::Vert5));
            }
        }
    }

    for reduced in ["false", "true"] {
        for preset in [2, 5, 6] {
            let mut cfg = Config::new(136, 72);
            cfg.preset = Preset::new(preset).unwrap();
            cfg.preset_overrides = vec![
                ("reduced_tx_part_set".to_owned(), reduced.to_owned()),
                ("tx_partition_search".to_owned(), "true".to_owned()),
                ("inter_tx_split".to_owned(), "16".to_owned()),
            ];
            cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
            let frames = moving_frames(&cfg, 3);
            let (units, recons) = encode_base_layer(&cfg, frames);
            let label = format!("tx_part_p{preset}_red_{reduced}");
            assert_same_samples(&decode(&units.concat()), &recons.concat(), &label);
        }
    }
}

#[test]
#[ignore = "requires avmdec oracle"]
fn avm_decodes_tx_partition_rect_and_64pt_like_splot() {
    let avmdec = required_avm_decoder();
    for reduced in ["false", "true"] {
        for preset in [2, 5, 6] {
            let mut cfg = Config::new(136, 72);
            cfg.preset = Preset::new(preset).unwrap();
            cfg.preset_overrides = vec![
                ("reduced_tx_part_set".to_owned(), reduced.to_owned()),
                ("tx_partition_search".to_owned(), "true".to_owned()),
                ("inter_tx_split".to_owned(), "16".to_owned()),
            ];
            cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
            let units = encode_units(&cfg, moving_frames(&cfg, 3));
            let name = format!("avm_tx_part_p{preset}_red_{reduced}");
            let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Eight, &name);
            assert_same_samples(&avm, &decode(&units.concat()), &name);
        }
    }
}

#[test]
fn residual_stats_ranks_directional_and_64pt_splits_on_all_shapes() {
    use crate::encoder_syntax::TxPartition;
    use crate::tx_partition::rank_tx_partitions;

    let top = |res: &[i32], shape: (usize, usize), allowed: &[TxPartition], costs: &[u32]| {
        rank_tx_partitions((res, shape.0, shape), allowed, costs, 400 << 16, 2)[0]
    };
    let allowed_16x4 = [TxPartition::None, TxPartition::Vert, TxPartition::Vert4];
    let costs_3 = [256u32, 512, 768];
    let mut res_16x4 = vec![0i32; 16 * 4];
    for r in 0..4 {
        res_16x4[r * 16..r * 16 + 4].fill(80);
    }
    assert_ne!(
        top(&res_16x4, (16, 4), &allowed_16x4, &costs_3),
        TxPartition::None
    );

    let allowed_4x16 = [TxPartition::None, TxPartition::Horz, TxPartition::Horz4];
    let mut res_4x16 = vec![0i32; 4 * 16];
    res_4x16[..16].fill(80);
    assert_ne!(
        top(&res_4x16, (4, 16), &allowed_4x16, &costs_3),
        TxPartition::None
    );

    let allowed_sq = [
        TxPartition::None,
        TxPartition::Split,
        TxPartition::Horz,
        TxPartition::Vert,
    ];
    let costs_4 = [256u32, 768, 512, 512];
    let mut res_horz = vec![0i32; 16 * 16];
    res_horz[..8 * 16].fill(60);
    assert_eq!(
        top(&res_horz, (16, 16), &allowed_sq, &costs_4),
        TxPartition::Horz
    );

    let res_flat = vec![2i32; 16 * 16];
    assert_eq!(
        top(&res_flat, (16, 16), &allowed_sq, &costs_4),
        TxPartition::None
    );

    let mut res_64x64 = vec![0i32; 64 * 64];
    for r in 0..64 {
        for c in 0..64 {
            res_64x64[r * 64 + c] = if (r + c) & 1 == 0 { 40 } else { -40 };
        }
    }
    assert_eq!(
        top(&res_64x64, (64, 64), &allowed_sq, &costs_4),
        TxPartition::Split
    );
}

#[test]
fn mc_cache_preserves_shared_chroma_across_horz3_rollback() {
    use crate::encoder_syntax::{IntraTileSyntax, Partition, TxPartition};

    let (mut ref_u, mut ref_v) = (vec![128u16; 32 * 32], vec![128u16; 32 * 32]);
    for r in 0..8 {
        for c in 0..8 {
            ref_u[r * 32 + c] = 40 + (r as u16 * 13 + c as u16 * 5);
            ref_v[r * 32 + c] = 210 - (r as u16 * 9 + c as u16 * 7);
        }
    }
    let (seq, refs, inter, src, pred) = inter_mc_test_setup(
        [vec![128; 64 * 64], ref_u, ref_v],
        [vec![150; 64 * 64], vec![100; 32 * 32], vec![160; 32 * 32]],
    );
    let setup = || {
        let mut s = IntraTileSyntax::new(&seq, &inter.core, &refs, 0).unwrap();
        let tile = crate::padded_source::Source::for_tile(&src, PixelFormat::Yuv420, &s);
        s.samples.set_source(&tile).unwrap();
        let mut node = s.superblock_root(0, 0);
        s.begin_superblock(node);
        for part in [
            Partition::Horz,
            Partition::Vert,
            Partition::Horz,
            Partition::Vert,
        ] {
            node = s.children(node, part).unwrap()[0];
        }
        let children = s.children(node, Partition::Horz3).unwrap();
        assert_eq!(children.len(), 4);
        let mut blk = Vec::new();
        for &child in &children[..3] {
            let l = s.leaf(child).unwrap();
            s.plan_inter_leaf_into(&l, pred, TxPartition::None, &mut blk)
                .unwrap();
            s.publish_inter_leaf(&l, true).unwrap();
        }
        let last_leaf = s.leaf(children[3]).unwrap();
        assert_eq!(last_leaf.dimensions().unwrap(), (16, 4));
        assert!(last_leaf.has_chroma());
        let snap = s.snapshot(children[3]).unwrap();
        (s, last_leaf, snap)
    };

    let (mut cached, leaf_c, snap_c) = setup();
    let base_mc = cached.inter_mc_predict_count();
    let mut blk_c = Vec::new();
    cached
        .plan_inter_leaf_into(&leaf_c, pred, TxPartition::None, &mut blk_c)
        .unwrap();
    assert_eq!(cached.inter_mc_predict_count(), base_mc);
    cached.restore(&snap_c).unwrap();
    cached
        .plan_inter_leaf_into(&leaf_c, pred, TxPartition::Vert, &mut blk_c)
        .unwrap();
    assert_eq!(cached.inter_mc_predict_count(), base_mc);

    let (mut uncached, leaf_u, _) = setup();
    let mut blk_u = Vec::new();
    uncached
        .plan_inter_leaf_into(&leaf_u, pred, TxPartition::Vert, &mut blk_u)
        .unwrap();
    assert_eq!(blk_c.len(), blk_u.len());
    for (tx_c, tx_u) in blk_c.iter().zip(&blk_u) {
        let (mut res_c, mut res_u) = (Vec::new(), Vec::new());
        cached.samples.block_residual(tx_c, &mut res_c).unwrap();
        uncached.samples.block_residual(tx_u, &mut res_u).unwrap();
        assert_eq!(res_c, res_u, "plane {} mismatch", tx_c.plane);
    }
}
