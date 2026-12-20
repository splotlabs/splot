// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit, determinism, loop-filter skip, empty-level, and decoder-oracle tests
//! for `PresetParams::fast_md`.

use crate::lookahead::Lookahead;
use crate::preset::PresetContext;
use crate::test_support::{
    all_filters_config, assert_same_samples, avm_decode, avm_decoder, decode, encode_base_layer,
    encode_units, moving_frames,
};
use crate::{BitDepth, Config, PixelFormat, Preset, RateControlMode, SourceFrame};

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
    let base_cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, None, 3, true);
    let base_frames = moving_frames(&base_cfg, 6);
    let default_stream: Vec<u8> = encode_units(&base_cfg, base_frames.clone()).concat();

    let level0_cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("0"), 3, true);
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
            ("1", 3, true),
            ("2", 3, true),
            ("2", 3, false),
            ("2", 0, false),
            ("0,1,2,2", 3, true),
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
        let mut cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 3, false);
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
            let cfg = fast_md_config(bit_depth, chroma, Some(level), 3, filters);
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
    use crate::encoder_syntax::{CoeffLevels, TxType};

    let mut grid = CoeffLevels::new(4, 4, TxType::HDct).unwrap();
    grid.set(0, 0, 9).unwrap();
    assert_eq!(grid.level()[0], 9);
    grid.set(0, 0, 0).unwrap();
    assert_eq!(grid.level()[0], 0);

    let mut cdef_cfg = fast_md_config(BitDepth::Eight, PixelFormat::Yuv420, Some("2"), 3, true);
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
}
