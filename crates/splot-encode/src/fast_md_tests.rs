// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit, determinism, loop-filter skip, empty-level, and decoder-oracle tests
//! for `PresetParams::fast_md`.

use crate::encoder_syntax::{CompoundMode, InterPrediction};
use crate::lookahead::Lookahead;
use crate::preset::PresetContext;
use crate::test_support::{
    all_filters_config, assert_same_samples, avm_decode, avm_decoder, decode, encode_base_layer,
    encode_units, moving_frames,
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
            ("0,1,2,2", 4, true),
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

#[test]
fn fast_md_lookahead_uses_quarter_scale_on_hd() {
    let mut cfg = Config::new(1280, 720);
    cfg.preset = Preset::new(10).unwrap();
    cfg.preset_overrides = vec![("fast_md".to_owned(), "2".to_owned())];
    let resolved = cfg.resolve().unwrap();
    let mut la = Lookahead::new(&cfg, &resolved.normal.params, None);
    assert_eq!(la.block_luma(), 32);
    assert_eq!(la.grid(), (40, 23));

    for pts in 0..2 {
        let luma: Vec<u16> = (0..1280 * 720)
            .map(|i| (((i + pts * 17) % 120) + 40) as u16)
            .collect();
        let chroma = vec![128u16; 640 * 360];
        let frame = SourceFrame::new(&cfg, pts as u64, [luma, chroma.clone(), chroma]).unwrap();
        let _ = la.push(&frame, pts as u64);
    }
    assert!(la.kept_motion((1, 0)).is_some());
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_fast_md_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "420_8b"),
        (PixelFormat::Yuv420, BitDepth::Ten, "420_10b"),
        (PixelFormat::Yuv444, BitDepth::Eight, "444_8b"),
    ] {
        for (level, filters) in [("1", true), ("2", true), ("2", false), ("0,1,2,2", true)] {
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

#[test]
fn fast_dct_round_trip_matches_decoder_inverse() {
    use crate::kernels::ForwardTransform2d;
    use splot_recon::{
        InverseTransform1dType, InverseTransform2d, InverseTransform2dDim,
        inverse_transform_2d_with, transform_shift,
    };

    let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |bits: u32| -> i32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let span = (1u64 << (bits + 1)) - 1;
        (seed % span) as i32 - ((1 << bits) - 1)
    };
    for lw in 2u32..=6 {
        for lh in 2u32..=6 {
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                let bits = u32::from(bd.bits());
                let tx = ForwardTransform2d::new(lw, lh, dct, dct, bd).unwrap();
                let res_len = tx.residual_len();
                let coeff_len = tx.coeff_width() * tx.coeff_height();
                for pattern in 0..3 {
                    let residual: Vec<i32> = match pattern {
                        0 => (0..res_len).map(|_| next(bits)).collect(),
                        1 => vec![(1 << bits) - 1; res_len],
                        _ => (0..res_len)
                            .map(|i| {
                                if i % 2 == 0 {
                                    -(1 << bits) + 1
                                } else {
                                    (1 << bits) - 1
                                }
                            })
                            .collect(),
                    };
                    let mut coeffs = vec![0i32; coeff_len];
                    tx.forward_fast_dct(&residual, &mut coeffs).unwrap();
                    let mut ref_coeffs = vec![0i32; coeff_len];
                    crate::kernels::kernels()
                        .forward_transform_2d(&tx, &residual, &mut ref_coeffs)
                        .unwrap();
                    let max_coeff_diff = coeffs
                        .iter()
                        .zip(&ref_coeffs)
                        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                        .max()
                        .unwrap_or(0);
                    let ref_peak = ref_coeffs
                        .iter()
                        .map(|c| u64::from(c.unsigned_abs()))
                        .max()
                        .unwrap_or(0);
                    assert!(
                        max_coeff_diff * 100 <= ref_peak + 1000,
                        "shape ({lw},{lh}) bd={bits} pat={pattern}: coeff diff={max_coeff_diff} peak={ref_peak}"
                    );
                    let (row_shift, col_shift) = transform_shift(lw, lh).unwrap();
                    let params = InverseTransform2d {
                        log2_width: lw,
                        log2_height: lh,
                        lossless: false,
                        row_type: dct,
                        col_type: dct,
                        row_shift,
                        col_shift,
                        bit_depth: bd,
                    };
                    let mut recon = vec![0i32; coeff_len];
                    inverse_transform_2d_with(
                        crate::test_simd_backend(),
                        &params,
                        &coeffs,
                        &mut recon,
                    )
                    .unwrap();
                    let (px, py) = (usize::from(lw > 5), usize::from(lh > 5));
                    let (w, h) = (tx.coeff_width(), tx.coeff_height());
                    let tol = match (bd, lw > 5 || lh > 5) {
                        (BitDepth::Eight, false) => 4.0,
                        (BitDepth::Eight, true) => 6.0,
                        (BitDepth::Ten, false) => 16.0,
                        (BitDepth::Ten, true) => 20.0,
                    };
                    let mut worst = 0.0f64;
                    for y in 0..h {
                        for x in 0..w {
                            let mut sum = 0.0;
                            for dy in 0..=py {
                                for dx in 0..=px {
                                    sum += f64::from(
                                        residual[((y << py) + dy) * (w << px) + (x << px) + dx],
                                    );
                                }
                            }
                            let target = sum / f64::from(1u32 << (px + py));
                            worst = worst.max((f64::from(recon[y * w + x]) - target).abs());
                        }
                    }
                    assert!(
                        worst <= tol,
                        "shape ({lw},{lh}) bd={bits} pat={pattern}: worst={worst} > tol={tol}"
                    );
                }
            }
        }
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
fn fast_md_stage3_fast_hme_single_frame_lookahead() {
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
    assert_same_samples(&decode(&stream_1t), &recons.concat(), "stage3-fast-hme");
    let mut cfg_2t = cfg.clone();
    cfg_2t.threads = splot_parallel::ThreadCount::from(2);
    assert_eq!(encode_units(&cfg_2t, frames).concat(), stream_1t);
}

#[test]
#[ignore = "requires avmdec oracle"]
fn avm_decodes_fast_md_stage3_and_screen_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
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
        ("warp".into(), "1".into()),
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
/// that half. The control covers it in frames 0 and 1 too.
#[test]
fn fast_md_level2_base_frame_searches_its_second_past_reference() {
    let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 4, false);
    (cfg.width, cfg.height) = (128, 128);
    cfg.preset_overrides.extend([
        ("bitrate_mini_gop_size".into(), "2".into()),
        ("mini_gop_size".into(), "2".into()),
        ("fast_me".into(), "1".into()),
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

/// New noise in every frame makes the mean of two references a better
/// prediction than one reference. Preset 10 has `tip` 0 and
/// `compound_candidates` 1; of these presets only 8 has `opfl`. Level 2 tries
/// references 0 to 2, so a `NEARMV` of a later one is TIP.
#[test]
fn fast_md_level2_codes_tip_second_skip_mode_searched_compounds_and_optical_flow() {
    for (preset, has_all, has_optflow) in [(8, true, true), (9, true, false), (10, false, false)] {
        let mut cfg = Config::new(192, 128);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 140 };
        cfg.preset_overrides = ["fast_filter_search=0", "mini_gop_size=4"]
            .iter()
            .filter_map(|item| item.split_once('='))
            .map(|(field, value)| (field.to_owned(), value.to_owned()))
            .collect();
        let mut encoder = Encoder::new(cfg.clone()).unwrap();
        encoder.start_decision_trace(
            DecisionTraceRequest::new(0..9, usize::MAX, usize::MAX)
                .with_kind(DecisionKind::CommittedBlocks),
        );
        let mut seed = 1u32;
        let frames: [SourceFrame; 9] = core::array::from_fn(|index| {
            let pts = index as u64;
            let texture = crate::lookahead::tests::frame(&cfg, pts, 2 * pts as usize, 0);
            let planes = texture.samples().map(|mut plane| {
                for sample in &mut plane {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    *sample += (seed >> 16) as u16 % 60;
                }
                plane
            });
            SourceFrame::new(&cfg, pts, planes).unwrap()
        });
        let (units, recons) = encode_base_layer(&cfg, frames.clone());
        let label = format!("preset {preset}");
        assert_same_samples(&decode(&units.concat()), &recons.concat(), &label);
        for frame in frames {
            encoder.send_frame(frame).unwrap();
        }
        encoder.flush().unwrap();
        while encoder.receive_packet().unwrap().is_some() {}
        let [mut skip, mut tip, mut compound, mut optflow] = [0; 4];
        for event in encoder.take_decision_trace().unwrap().events {
            if let DecisionEvent::Committed(node) = event
                && let CommittedData::Block(leaf) = node.data
                && let LeafPrediction::Inter(prediction) = leaf.prediction
            {
                if let InterPrediction::Compound(modes) = prediction {
                    optflow += usize::from(modes.optflow);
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
            [true, has_all, has_all, has_optflow],
            "preset {preset}: {skip} SKIPMODE, {tip} TIP, {compound} compound, {optflow} optical flow"
        );
    }
}

/// A page of random text in 32 shades, `step` luma levels apart, scrolled up
/// by `lines`.
fn text_page(cfg: &Config, pts: u64, lines: usize, step: u16) -> SourceFrame {
    let sizes = cfg.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let (width, height) = (sizes[plane].width(), sizes[plane].height());
        let sample = |at: usize| {
            let (x, y) = (at % width, at / width + lines);
            let mixed = ((x + y * width) as u32).wrapping_mul(0x9E37_79B1);
            let mixed = (mixed ^ mixed >> 15).wrapping_mul(0x85EB_CA77);
            if plane > 0 {
                128
            } else if x % 8 < 6 && y % 12 < 8 && mixed >> 8 & 1 == 0 {
                235 - (mixed >> 27) as u16 * step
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
