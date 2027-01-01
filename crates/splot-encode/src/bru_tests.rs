// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::num::NonZeroU32;

use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    FrameHeaderParseInput, RefSlotFacts, ReferenceHeaderState, parse_frame_header_core,
};
use splot_core::headers::sequence::{SequenceHeader, parse_sequence_header};
use splot_core::headers::tile_group::{TileGroupLayout, parse_tile_group_structure_with_bru};
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use splot_parallel::ThreadCount;
use splot_recon::{BitDepth, PixelFormat};

use super::*;
use crate::config::{Config, RateControlMode, TileLayout};
use crate::error::Error;
use crate::preset::Preset;
use crate::test_support::{
    assert_same_samples, avm_decode, decode, encode_units, required_avm_decoder,
};

/// Independent brute-force § 7.2 `bru_region_valid()` checker for tests.
fn bru_region_valid_reference(sb_rows: usize, sb_cols: usize, modes: &[BruMode]) -> bool {
    assert_eq!(modes.len(), sb_rows * sb_cols);
    let mut rects: Vec<(usize, usize, usize, usize)> = Vec::new();
    for r in 0..sb_rows {
        for c in 0..sb_cols {
            if modes[r * sb_cols + c] == BruMode::Active {
                rects.push((
                    r.saturating_sub(1),
                    (r + 2).min(sb_rows),
                    c.saturating_sub(1),
                    (c + 2).min(sb_cols),
                ));
            }
        }
    }
    loop {
        let mut merged = false;
        'outer: for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let (t1, b1, l1, r1) = rects[i];
                let (t2, b2, l2, r2) = rects[j];
                if t1 < b2 && t2 < b1 && l1 < r2 && l2 < r1 {
                    rects[i] = (t1.min(t2), b1.max(b2), l1.min(l2), r1.max(r2));
                    rects.swap_remove(j);
                    merged = true;
                    break 'outer;
                }
            }
        }
        if !merged {
            break;
        }
    }
    for (top, bottom, left, right) in rects {
        for r in top..bottom {
            for c in left..right {
                if modes[r * sb_cols + c] == BruMode::Inactive {
                    return false;
                }
            }
        }
    }
    true
}

#[test]
fn build_bru_mode_grid_satisfies_spec_region_valid() {
    let g = build_bru_mode_grid(1, 1, &[true]);
    assert_eq!(g, vec![BruMode::Active]);
    assert!(bru_region_valid_reference(1, 1, &g));

    let mut active = vec![false; 5];
    active[0] = true;
    active[4] = true;
    let g = build_bru_mode_grid(1, 5, &active);
    assert_eq!(
        g,
        vec![
            BruMode::Active,
            BruMode::Support,
            BruMode::Inactive,
            BruMode::Support,
            BruMode::Active,
        ]
    );
    assert!(bru_region_valid_reference(1, 5, &g));

    let mut diag = vec![false; 25];
    diag[0] = true;
    diag[2 * 5 + 2] = true;
    diag[4 * 5 + 4] = true;
    let g = build_bru_mode_grid(5, 5, &diag);
    assert!(bru_region_valid_reference(5, 5, &g));
    assert!(g.iter().all(|&m| m != BruMode::Inactive));

    let mut state = 0x5EED_CAFEu64;
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        state
    };
    for rows in 1..=8 {
        for cols in 1..=8 {
            for _ in 0..8 {
                let mut active = vec![false; rows * cols];
                for cell in &mut active {
                    *cell = (next_u64() >> 61) == 0;
                }
                let grid = build_bru_mode_grid(rows, cols, &active);
                assert!(
                    bru_region_valid_reference(rows, cols, &grid),
                    "invalid grid for {rows}x{cols}"
                );
                for (i, &is_act) in active.iter().enumerate() {
                    assert_eq!(grid[i] == BruMode::Active, is_act);
                }
            }
        }
    }
}

fn low_delay_bru_config(width: u32, height: u32, preset: u8) -> Config {
    let mut config = Config::new(width, height);
    config.preset = Preset::new(preset).unwrap();
    config.bru = true;
    config.threads = ThreadCount::from(1);
    config.preset_overrides = vec![
        ("mini_gop_size".into(), "1".into()),
        ("bitrate_mini_gop_size".into(), "1".into()),
        ("lookahead_frames".into(), "1".into()),
    ];
    config
}

#[test]
fn config_validation_rejects_incompatible_bru_modes() {
    let mut cfg = Config::new(64, 64);
    cfg.bru = true;
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.keyint = NonZeroU32::new(1).unwrap();
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.single_picture = true;
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.embedded_layers = 2;
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.preset_overrides
        .push(("max_tlayer_id".into(), "1".into()));
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.preset_overrides
        .push(("open_loop_key".into(), "1".into()));
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.preset_overrides
        .push(("switch_frames".into(), "1".into()));
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.preset_overrides
        .push(("implicit_output".into(), "true".into()));
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    let mut cfg = low_delay_bru_config(64, 64, 8);
    cfg.preset_overrides
        .push(("sef_repeat".into(), "true".into()));
    assert!(matches!(cfg.validate(), Err(Error::BruWith { .. })));

    assert!(low_delay_bru_config(64, 64, 8).validate().is_ok());
}

fn make_frame(config: &Config, pts: u64, bias: u16) -> SourceFrame {
    let max = config.bit_depth.max_sample();
    let shift = config.bit_depth.bits().saturating_sub(8);
    let sizes = config.plane_sizes().unwrap();
    let mut planes: [Vec<u16>; 3] = Default::default();
    for (p, size) in sizes.iter().enumerate() {
        let (w, h) = (size.width(), size.height());
        let mut buf = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let v = if p == 0 {
                    ((x * 3 + y * 5 + usize::from(bias)) % 220 + 16) << shift
                } else {
                    (((x * 2 + y * 3 + p * 37 + usize::from(bias)) % 180) + 32) << shift
                };
                buf.push((v as u16).min(max));
            }
        }
        planes[p] = buf;
    }
    SourceFrame::new(config, pts, planes).unwrap()
}

fn patch_luma_rect(
    config: &Config,
    base: &SourceFrame,
    pts: u64,
    (x0, y0, w, h): (usize, usize, usize, usize),
    delta: u16,
) -> SourceFrame {
    let max = config.bit_depth.max_sample();
    let shift = config.bit_depth.bits().saturating_sub(8);
    let sizes = config.plane_sizes().unwrap();
    let mut planes = base.samples();
    let yw = sizes[0].width();
    let yh = sizes[0].height();
    for y in y0..(y0 + h).min(yh) {
        for x in x0..(x0 + w).min(yw) {
            let idx = y * yw + x;
            planes[0][idx] = (planes[0][idx].wrapping_add(delta << shift)) % (max + 1);
        }
    }
    if !config.chroma.is_monochrome() {
        let sx = usize::from(matches!(
            config.chroma,
            PixelFormat::Yuv420 | PixelFormat::Yuv422
        ));
        let sy = usize::from(matches!(config.chroma, PixelFormat::Yuv420));
        for p in 1..3 {
            let cw = sizes[p].width();
            let ch = sizes[p].height();
            for y in (y0 >> sy)..((y0 + h) >> sy).min(ch) {
                for x in (x0 >> sx)..((x0 + w) >> sx).min(cw) {
                    let idx = y * cw + x;
                    planes[p][idx] =
                        (planes[p][idx].wrapping_add((delta / 2) << shift)) % (max + 1);
                }
            }
        }
    }
    SourceFrame::new(config, pts, planes).unwrap()
}

/// Summary of parsed BRU syntax across a stream's coded frames.
#[derive(Debug)]
struct ParsedBruFrame {
    use_bru: Option<bool>,
    bru_ref: Option<u32>,
    bru_inactive: Option<bool>,
    allow_intrabc: Option<bool>,
    tile_actives: Vec<bool>,
}

fn inspect_bru_stream(units: &[Vec<u8>]) -> (bool, Vec<ParsedBruFrame>) {
    let annexb: Vec<u8> = units.iter().flatten().copied().collect();
    let parsed_obus = parse_annex_b_obus_partial(&annexb);
    let mut enable_bru = false;
    let mut seq_hdr: Option<SequenceHeader> = None;
    let mut refs = ReferenceHeaderState::empty(16);
    let mut frames = Vec::new();

    for obu in &parsed_obus.obus {
        match obu.header.obu_type {
            ObuType::SequenceHeader => {
                let mut r = BitReader::new(obu.payload, ByteOffset::new(0));
                let seq = parse_sequence_header(&mut r).unwrap();
                enable_bru = seq.inter.enable_bru;
                refs = ReferenceHeaderState::empty(16);
                seq_hdr = Some(seq);
            }
            ObuType::ClosedLoopKey | ObuType::RegularTileGroup => {
                let seq = seq_hdr.as_ref().unwrap();
                let mut r = BitReader::new(obu.payload, ByteOffset::new(0));
                assert_eq!(r.read_bit().unwrap(), 1, "is_first_tile_group");
                let input = FrameHeaderParseInput {
                    obu_type: obu.header.obu_type,
                    obu_mlayer_id: EmbeddedLayerId::BASE,
                    obu_tlayer_id: TemporalLayerId::BASE,
                    first_picture_in_tu: true,
                    active_sequence: Some(seq),
                    mfh_record: None,
                    reference_state: Some(&refs),
                };
                let core = parse_frame_header_core(&mut r, &input).unwrap();
                let mut tile_actives = Vec::new();
                let inter = core.inter.as_ref();
                let use_bru = inter.and_then(|i| i.use_bru);
                let bru_ref = inter.and_then(|i| i.bru_ref);
                let bru_inactive = inter.and_then(|i| i.bru_inactive);
                let allow_intrabc = inter.and_then(|i| i.allow_intrabc);
                if use_bru == Some(true)
                    && bru_inactive == Some(false)
                    && let Some(ti) = core.tile_info.as_ref()
                {
                    let layout = TileGroupLayout::from(ti);
                    let _ = parse_tile_group_structure_with_bru(
                        &mut r,
                        layout,
                        obu.payload.len() as u64,
                        Some(&mut tile_actives),
                    )
                    .unwrap();
                }
                frames.push(ParsedBruFrame {
                    use_bru,
                    bru_ref,
                    bru_inactive,
                    allow_intrabc,
                    tile_actives,
                });
                let is_clk = obu.header.obu_type == ObuType::ClosedLoopKey;
                if is_clk {
                    refs.clk_reset(16);
                }
                let facts = RefSlotFacts::from_header(
                    &core,
                    seq,
                    EmbeddedLayerId::BASE,
                    TemporalLayerId::BASE,
                    Some(&refs),
                )
                .unwrap();
                refs.apply_refresh(core.refresh_frame_flags.unwrap(), is_clk, facts);
            }
            _ => {}
        }
    }
    (enable_bru, frames)
}

#[test]
fn bru_inactive_and_partial_active_roundtrip_and_validate() {
    let mut config = low_delay_bru_config(200, 152, 8);
    config.rate_control = RateControlMode::Crf { crf: 32 };
    config
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));

    let f0 = make_frame(&config, 0, 0);
    let f1 = make_frame(&config, 1, 0); // identical to f0 -> bru_inactive = 1
    let f2 = patch_luma_rect(&config, &f0, 2, (0, 0, 48, 48), 90); // top-left SB only -> bru_inactive = 0
    let f3 = patch_luma_rect(&config, &f0, 3, (0, 0, 48, 48), 90); // identical to f2 -> bru_inactive = 1
    let f4 = make_frame(&config, 4, 12); // a pan of the frame, no cut -> use_bru = 0
    let f5 = patch_luma_rect(&config, &f4, 5, (128, 80, 64, 64), 80); // bottom-right border SB -> bru_inactive = 0

    let units = encode_units(&config, [f0, f1, f2, f3, f4, f5]);
    assert_eq!(units.len(), 6);

    let (enable_bru, parsed) = inspect_bru_stream(&units);
    assert!(enable_bru, "sequence header must set enable_bru = 1");
    assert_eq!(parsed.len(), 6);
    assert_eq!(parsed[1].use_bru, Some(true));
    assert!(parsed[1].bru_ref.is_some());
    assert_eq!(parsed[1].bru_inactive, Some(true));
    assert!(
        units[1].len() < 40,
        "bru_inactive=1 unit should be tiny, got {} bytes",
        units[1].len()
    );
    assert_eq!(parsed[2].use_bru, Some(true));
    assert_eq!(parsed[2].bru_inactive, Some(false));
    assert_eq!(parsed[3].use_bru, Some(true));
    assert_eq!(parsed[3].bru_inactive, Some(true));
    assert_eq!(parsed[4].use_bru, Some(false));
    assert_eq!(parsed[5].use_bru, Some(true));
    assert_eq!(parsed[5].bru_inactive, Some(false));

    let annexb: Vec<u8> = units.iter().flatten().copied().collect();
    let decoded = decode(&annexb);
    let frame_bytes = 200 * 152 + 2 * 100 * 76;
    assert_eq!(decoded.len(), 6 * frame_bytes);
    assert_same_samples(
        &decoded[frame_bytes..2 * frame_bytes],
        &decoded[..frame_bytes],
        "f1==f0",
    );
    assert_ne!(
        &decoded[2 * frame_bytes..2 * frame_bytes + 48 * 200],
        &decoded[..48 * 200],
        "partial active frame 2 must update its changed top-left region"
    );
    assert_same_samples(
        &decoded[3 * frame_bytes..4 * frame_bytes],
        &decoded[2 * frame_bytes..3 * frame_bytes],
        "f3==f2",
    );
    assert_ne!(
        &decoded[5 * frame_bytes + 80 * 200..5 * frame_bytes + 144 * 200],
        &decoded[4 * frame_bytes + 80 * 200..4 * frame_bytes + 144 * 200],
        "partial active frame 5 must update its changed bottom-right region"
    );
}

#[test]
fn bru_multi_tile_emits_both_active_and_inactive_tiles_and_is_thread_deterministic() {
    let mut config = low_delay_bru_config(256, 256, 8);
    config.rate_control = RateControlMode::ConstantQp { qp: 120 };
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    config
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));

    let make_clip = |cfg: &Config| {
        let f0 = make_frame(cfg, 0, 5);
        let f1 = patch_luma_rect(cfg, &f0, 1, (8, 8, 40, 40), 100);
        let f2 = patch_luma_rect(cfg, &f0, 2, (8, 8, 40, 40), 100);
        let f3 = patch_luma_rect(cfg, &f1, 3, (192, 192, 48, 48), 95);
        [f0, f1, f2, f3]
    };

    let units_1 = encode_units(&config, make_clip(&config));
    let (enable_bru, parsed) = inspect_bru_stream(&units_1);
    assert!(enable_bru);
    assert_eq!(parsed[1].use_bru, Some(true));
    assert_eq!(parsed[1].bru_inactive, Some(false));
    assert_eq!(parsed[1].tile_actives, vec![true, false, false, false]);
    assert_eq!(parsed[2].use_bru, Some(true));
    assert_eq!(parsed[2].bru_inactive, Some(true));
    assert_eq!(parsed[3].use_bru, Some(true));
    assert_eq!(parsed[3].bru_inactive, Some(false));
    assert_eq!(parsed[3].tile_actives, vec![false, false, false, true]);

    let annexb_1: Vec<u8> = units_1.iter().flatten().copied().collect();
    let decoded = decode(&annexb_1);
    assert_eq!(decoded.len(), 4 * (256 * 256 * 3 / 2));

    for threads in [2usize, 8] {
        let mut cfg = config.clone();
        cfg.threads = ThreadCount::from(threads);
        let units_n = encode_units(&cfg, make_clip(&cfg));
        assert_eq!(
            units_n, units_1,
            "BRU bitstream must be identical on {threads} threads"
        );
    }
}

#[test]
fn bru_10bit_and_444_with_all_loop_filters_and_lossless() {
    let mut cfg10 = low_delay_bru_config(192, 128, 4);
    cfg10.bit_depth = BitDepth::Ten;
    cfg10.rate_control = RateControlMode::ConstantQp { qp: 140 };
    cfg10
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&cfg10, 0, 11);
    let f1 = patch_luma_rect(&cfg10, &f0, 1, (0, 0, 48, 48), 90);
    let f2 = patch_luma_rect(&cfg10, &f0, 2, (0, 0, 48, 48), 90);
    let units10 = encode_units(&cfg10, [f0, f1, f2]);
    let (enable_bru, parsed) = inspect_bru_stream(&units10);
    assert!(enable_bru);
    assert_eq!(parsed[1].bru_inactive, Some(false));
    assert_eq!(parsed[2].bru_inactive, Some(true));
    let annexb10: Vec<u8> = units10.iter().flatten().copied().collect();
    let dec10 = decode(&annexb10);
    assert_eq!(dec10.len(), 3 * 2 * (192 * 128 * 3 / 2));

    let mut cfg444 = low_delay_bru_config(192, 128, 6);
    cfg444.chroma = PixelFormat::Yuv444;
    cfg444.rate_control = RateControlMode::ConstantQp { qp: 110 };
    cfg444
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&cfg444, 0, 17);
    let f1 = patch_luma_rect(&cfg444, &f0, 1, (0, 0, 48, 48), 85);
    let f2 = patch_luma_rect(&cfg444, &f0, 2, (0, 0, 48, 48), 85);
    let units444 = encode_units(&cfg444, [f0, f1, f2]);
    let annexb444: Vec<u8> = units444.iter().flatten().copied().collect();
    let dec444 = decode(&annexb444);
    assert_eq!(dec444.len(), 3 * (192 * 128 * 3));

    let mut cfg_ll = low_delay_bru_config(192, 128, 8);
    cfg_ll.rate_control = RateControlMode::ConstantQp { qp: 0 };
    cfg_ll
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&cfg_ll, 0, 3);
    let f1 = make_frame(&cfg_ll, 1, 3);
    let f2 = patch_luma_rect(&cfg_ll, &f0, 2, (0, 0, 48, 48), 60);
    let expected: Vec<u8> = [&f0, &f1, &f2]
        .into_iter()
        .flat_map(|f| f.samples().into_iter().flatten().map(|v| v as u8))
        .collect();
    let units_ll = encode_units(&cfg_ll, [f0, f1, f2]);
    let annexb_ll: Vec<u8> = units_ll.iter().flatten().copied().collect();
    let dec_ll = decode(&annexb_ll);
    assert_same_samples(&dec_ll, &expected, "lossless-bru");
}

#[test]
fn bru_single_ref_and_4px_border_and_segmentation_roundtrip() {
    let mut cfg = low_delay_bru_config(132, 132, 6);
    cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    cfg.preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&cfg, 0, 11);
    let f1 = patch_luma_rect(&cfg, &f0, 1, (124, 124, 8, 8), 90);
    let f2 = patch_luma_rect(&cfg, &f1, 2, (0, 0, 32, 32), 85);
    let units = encode_units(&cfg, [f0, f1, f2]);
    let (enable_bru, parsed) = inspect_bru_stream(&units);
    assert!(enable_bru);
    assert_eq!(parsed[1].use_bru, Some(false));
    assert_eq!(parsed[2].use_bru, Some(true));
    assert_eq!(parsed[2].bru_inactive, Some(false));
    let annexb: Vec<u8> = units.iter().flatten().copied().collect();
    let _ = decode(&annexb);

    let mut seg = low_delay_bru_config(128, 128, 4);
    seg.rate_control = RateControlMode::ConstantQp { qp: 110 };
    seg.preset_overrides
        .push(("segmentation".into(), "1".into()));
    seg.preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let s0 = make_frame(&seg, 0, 17);
    let s1 = patch_luma_rect(&seg, &s0, 1, (0, 0, 48, 48), 95);
    let s2 = patch_luma_rect(&seg, &s1, 2, (64, 64, 48, 48), 80);
    let seg_units = encode_units(&seg, [s0, s1, s2]);
    let (_, seg_parsed) = inspect_bru_stream(&seg_units);
    assert_eq!(seg_parsed[1].use_bru, Some(true));
    assert_eq!(seg_parsed[1].bru_inactive, Some(false));
    assert_eq!(seg_parsed[2].use_bru, Some(true));
    assert_eq!(seg_parsed[2].bru_inactive, Some(false));
    let seg_annexb: Vec<u8> = seg_units.iter().flatten().copied().collect();
    let _ = decode(&seg_annexb);
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_oracle_bru_8bit_420_single_and_multi_tile() {
    let avmdec = required_avm_decoder();

    let mut cfg = low_delay_bru_config(200, 152, 6);
    cfg.rate_control = RateControlMode::Crf { crf: 32 };
    cfg.preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&cfg, 0, 0);
    let f1 = make_frame(&cfg, 1, 0);
    let f2 = patch_luma_rect(&cfg, &f0, 2, (0, 0, 48, 48), 90);
    let f3 = patch_luma_rect(&cfg, &f0, 3, (0, 0, 48, 48), 90);
    let f4 = make_frame(&cfg, 4, 77);
    let f5 = patch_luma_rect(&cfg, &f4, 5, (128, 80, 64, 64), 80);
    let units = encode_units(&cfg, [f0, f1, f2, f3, f4, f5]);
    let annexb: Vec<u8> = units.iter().flatten().copied().collect();
    let splot = decode(&annexb);
    let avm = avm_decode(
        &avmdec,
        &units,
        (200, 152),
        BitDepth::Eight,
        "bru-8bit-single",
    );
    assert_same_samples(&splot, &avm, "bru-8bit-single");

    let mut mt = low_delay_bru_config(256, 256, 6);
    mt.rate_control = RateControlMode::ConstantQp { qp: 120 };
    mt.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    mt.preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&mt, 0, 5);
    let f1 = patch_luma_rect(&mt, &f0, 1, (8, 8, 40, 40), 100);
    let f2 = patch_luma_rect(&mt, &f0, 2, (8, 8, 40, 40), 100);
    let f3 = patch_luma_rect(&mt, &f1, 3, (192, 192, 48, 48), 95);
    let units = encode_units(&mt, [f0, f1, f2, f3]);
    let annexb: Vec<u8> = units.iter().flatten().copied().collect();
    let splot = decode(&annexb);
    let avm = avm_decode(
        &avmdec,
        &units,
        (256, 256),
        BitDepth::Eight,
        "bru-8bit-multitile",
    );
    assert_same_samples(&splot, &avm, "bru-8bit-multitile");

    let mut wide = low_delay_bru_config(320, 200, 8);
    wide.rate_control = RateControlMode::ConstantQp { qp: 120 };
    wide.preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&wide, 0, 9);
    let f1 = make_frame(&wide, 1, 9);
    let f2 = patch_luma_rect(&wide, &f0, 2, (0, 0, 48, 48), 90);
    let f3 = patch_luma_rect(&wide, &f0, 3, (0, 0, 48, 48), 90);
    let units = encode_units(&wide, [f0, f1, f2, f3]);
    let avm = avm_decode(
        &avmdec,
        &units,
        (320, 200),
        BitDepth::Eight,
        "bru-8bit-wide",
    );
    let frame_bytes = 320 * 200 * 3 / 2;
    assert_eq!(avm.len(), 4 * frame_bytes);
    assert_same_samples(
        &avm[frame_bytes..2 * frame_bytes],
        &avm[..frame_bytes],
        "wide f1==f0",
    );
    assert_same_samples(
        &avm[3 * frame_bytes..4 * frame_bytes],
        &avm[2 * frame_bytes..3 * frame_bytes],
        "wide f3==f2",
    );
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_oracle_bru_10bit_and_444_with_loop_filters() {
    let avmdec = required_avm_decoder();

    let mut cfg10 = low_delay_bru_config(256, 192, 4);
    cfg10.bit_depth = BitDepth::Ten;
    cfg10.rate_control = RateControlMode::ConstantQp { qp: 140 };
    cfg10
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&cfg10, 0, 11);
    let f1 = patch_luma_rect(&cfg10, &f0, 1, (0, 0, 48, 48), 90);
    let f2 = patch_luma_rect(&cfg10, &f0, 2, (0, 0, 48, 48), 90);
    let f3 = patch_luma_rect(&cfg10, &f1, 3, (128, 64, 48, 48), 70);
    let units10 = encode_units(&cfg10, [f0, f1, f2, f3]);
    let annexb10: Vec<u8> = units10.iter().flatten().copied().collect();
    let splot10 = decode(&annexb10);
    let avm10 = avm_decode(
        &avmdec,
        &units10,
        (256, 192),
        BitDepth::Ten,
        "bru-10bit-filters",
    );
    assert_same_samples(&splot10, &avm10, "bru-10bit-filters");

    let mut cfg444 = low_delay_bru_config(256, 192, 4);
    cfg444.chroma = PixelFormat::Yuv444;
    cfg444.rate_control = RateControlMode::ConstantQp { qp: 120 };
    cfg444
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f0 = make_frame(&cfg444, 0, 17);
    let f1 = patch_luma_rect(&cfg444, &f0, 1, (0, 0, 48, 48), 85);
    let f2 = patch_luma_rect(&cfg444, &f0, 2, (0, 0, 48, 48), 85);
    let units444 = encode_units(&cfg444, [f0, f1, f2]);
    let annexb444: Vec<u8> = units444.iter().flatten().copied().collect();
    let splot444 = decode(&annexb444);
    let avm444 = avm_decode(
        &avmdec,
        &units444,
        (256, 192),
        BitDepth::Eight,
        "bru-444-filters",
    );
    assert_same_samples(&splot444, &avm444, "bru-444-filters");

    for (depth, chroma) in [
        (BitDepth::Ten, PixelFormat::Yuv422),
        (BitDepth::Ten, PixelFormat::Monochrome),
        (BitDepth::Eight, PixelFormat::Monochrome),
    ] {
        let mut cfg = low_delay_bru_config(256, 192, 6);
        cfg.bit_depth = depth;
        cfg.chroma = chroma;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
        cfg.preset_overrides
            .push(("max_block_log2".into(), "6".into()));
        let f0 = make_frame(&cfg, 0, 13);
        let f1 = patch_luma_rect(&cfg, &f0, 1, (0, 0, 32, 32), 2);
        let f2 = patch_luma_rect(&cfg, &f0, 2, (0, 0, 48, 48), 85);
        let units = encode_units(&cfg, [f0, f1, f2]);
        let splot = decode(&units.concat());
        let avm = avm_decode(&avmdec, &units, (256, 192), depth, "bru-roi-matrix");
        assert_same_samples(&splot, &avm, &format!("bru-roi {depth:?} {chroma:?}"));
    }
}

#[test]
fn bru_roi_weights_handle_empty_and_prune_sub_noise_only() {
    let mut cfg = low_delay_bru_config(192, 128, 6);
    cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
    cfg.preset_overrides
        .push(("max_block_log2".into(), "6".into()));

    assert_eq!(activity_roi_weights(None, (3, 2, 64)), vec![256; 6]);
    let flat_planes = [
        vec![128u16; 192 * 128],
        vec![128u16; 96 * 64],
        vec![128u16; 96 * 64],
    ];
    let flat = SourceFrame::new(&cfg, 0, flat_planes).unwrap();
    let flat_act =
        crate::xpsnr::Activity::new(None, &flat, [Some(&flat), Some(&flat)], (30, 1)).unwrap();
    assert_eq!(flat_act.spatial_activity((3, 2, 64)), vec![0; 6]);
    assert_eq!(
        activity_roi_weights(Some(&flat_act), (3, 2, 64)),
        vec![256; 6]
    );

    let f0 = make_frame(&cfg, 0, 11);
    let mut textured = f0.samples();
    for y in 0..64 {
        for x in 0..64 {
            textured[0][y * 192 + x] = (((x * 37 + y * 53) % 180) + 30) as u16;
        }
    }
    let f_tex = SourceFrame::new(&cfg, 1, textured).unwrap();
    let tex_act = crate::xpsnr::Activity::new(None, &f_tex, [Some(&f0), None], (30, 1)).unwrap();
    let w = activity_roi_weights(Some(&tex_act), (3, 2, 64));
    assert_eq!(w.len(), 6);
    assert!(w.iter().all(|&v| (256..=384).contains(&v)));

    let f1_noise = patch_luma_rect(&cfg, &f0, 1, (0, 0, 32, 32), 2);
    let units_noise = encode_units(&cfg, [f0.clone(), f1_noise]);
    let (_, parsed_noise) = inspect_bru_stream(&units_noise);
    assert_eq!(parsed_noise[1].bru_inactive, Some(true));

    let f1_real = patch_luma_rect(&cfg, &f0, 1, (0, 0, 48, 48), 90);
    let units_real = encode_units(&cfg, [f0.clone(), f1_real]);
    let (_, parsed_real) = inspect_bru_stream(&units_real);
    assert_eq!(parsed_real[1].bru_inactive, Some(false));

    let mut cfg_ll = low_delay_bru_config(192, 128, 6);
    cfg_ll.rate_control = RateControlMode::ConstantQp { qp: 0 };
    cfg_ll
        .preset_overrides
        .push(("max_block_log2".into(), "6".into()));
    let f1_ll = patch_luma_rect(&cfg_ll, &f0, 1, (0, 0, 16, 16), 1);
    let units_ll = encode_units(&cfg_ll, [f0, f1_ll]);
    let (_, parsed_ll) = inspect_bru_stream(&units_ll);
    assert_eq!(parsed_ll[1].bru_inactive, Some(false));
}

fn bru_intrabc_frames(cfg: &Config, sb_size: usize) -> Vec<SourceFrame> {
    let w = cfg.width as usize;
    let h = cfg.height as usize;
    let mut f0 = make_frame(cfg, 0, 17).samples();
    let x_support = 3 * sb_size;
    let x_active = 4 * sb_size;
    let x_reset_src = sb_size;
    for y in 0..32.min(h) {
        for x in 0..32.min(w.saturating_sub(x_support)) {
            let pat = ((x * 29 + y * 43) % 160 + 40) as u16;
            f0[0][y * w + x_support + x] = pat;
            if x_reset_src + x < w {
                f0[0][y * w + x_reset_src + x] = pat;
            }
        }
    }
    let f0 = SourceFrame::new(cfg, 0, f0).unwrap();
    let mut p1 = f0.samples();
    for y in 0..32.min(h) {
        for x in 0..32.min(w) {
            p1[0][y * w + x] = (p1[0][y * w + x] + 95) % 240;
        }
        for x in 0..32.min(w.saturating_sub(x_active)) {
            let pat = ((x * 29 + y * 43) % 160 + 40) as u16;
            p1[0][y * w + x_active + x] = pat;
        }
    }
    let f1 = SourceFrame::new(cfg, 1, p1).unwrap();
    let mut p2 = f1.samples();
    for y in 0..32.min(h) {
        for x in 0..32.min(w) {
            p2[0][y * w + x] = (p2[0][y * w + x] + 50) % 240;
        }
    }
    let f2 = SourceFrame::new(cfg, 2, p2).unwrap();
    vec![f0, f1, f2]
}

fn bru_intrabc_config(
    w: u32,
    h: u32,
    max_log2: &str,
    depth: BitDepth,
    chroma: PixelFormat,
    threads: usize,
) -> Config {
    let mut cfg = low_delay_bru_config(w, h, 4);
    cfg.bit_depth = depth;
    cfg.chroma = chroma;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 90 };
    cfg.threads = ThreadCount::from(threads);
    cfg.preset_overrides.extend([
        ("max_block_log2".into(), max_log2.into()),
        ("intrabc".into(), "true".into()),
        ("intrabc_local".into(), "true".into()),
        ("intrabc_inter".into(), "true".into()),
    ]);
    cfg
}

#[test]
fn bru_with_intrabc_sb64_and_sb128_roundtrip_and_thread_deterministic() {
    for (sb_size, max_log2, w, h) in [(64usize, "6", 320u32, 128u32), (128, "7", 640, 256)] {
        let cfg1 = bru_intrabc_config(w, h, max_log2, BitDepth::Eight, PixelFormat::Yuv420, 1);
        let frames = bru_intrabc_frames(&cfg1, sb_size);
        let units1 = encode_units(&cfg1, frames.clone());
        let ibc_blocks =
            crate::test_support::count_committed_blocks(&cfg1, frames.clone(), 1..2, |pred| {
                matches!(pred, crate::trace::LeafPrediction::IntraBlockCopy(_))
            });
        assert!(ibc_blocks > 0, "sb{sb_size}: expected coded IntraBC blocks");
        let (_, parsed) = inspect_bru_stream(&units1);
        assert_eq!(parsed[1].use_bru, Some(true), "sb{sb_size}");
        assert_eq!(parsed[1].bru_inactive, Some(false), "sb{sb_size}");
        assert_eq!(parsed[1].allow_intrabc, Some(true), "sb{sb_size}");
        let decoded = decode(&units1.concat());
        assert_eq!(decoded.len(), 3 * (w as usize * h as usize * 3 / 2));
        for threads in [2usize, 8] {
            let units_t = encode_units(
                &bru_intrabc_config(
                    w,
                    h,
                    max_log2,
                    BitDepth::Eight,
                    PixelFormat::Yuv420,
                    threads,
                ),
                frames.clone(),
            );
            assert!(units_t == units1, "sb{sb_size} 1T != {threads}T");
        }
    }
}

#[test]
fn bru_sb256_max_block_log2_8_lossy_metrics_and_roundtrip() {
    let mut cfg = low_delay_bru_config(512, 256, 8);
    cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
    cfg.preset_overrides
        .push(("max_block_log2".into(), "8".into()));
    let f0 = make_frame(&cfg, 0, 7);
    let f1 = patch_luma_rect(&cfg, &f0, 1, (0, 0, 64, 64), 85);
    let units = encode_units(&cfg, [f0, f1]);
    let (_, parsed) = inspect_bru_stream(&units);
    assert_eq!(parsed[1].use_bru, Some(true));
    assert_eq!(parsed[1].bru_inactive, Some(false));
    let decoded = decode(&units.concat());
    assert_eq!(decoded.len(), 2 * (512 * 256 * 3 / 2));
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_oracle_bru_with_intrabc() {
    let avmdec = required_avm_decoder();
    for ((sb_size, max_log2, w, h), depth, chroma) in [
        (
            (64usize, "6", 320u32, 128u32),
            BitDepth::Eight,
            PixelFormat::Yuv420,
        ),
        (
            (64usize, "6", 320u32, 128u32),
            BitDepth::Ten,
            PixelFormat::Yuv420,
        ),
        (
            (64usize, "6", 320u32, 128u32),
            BitDepth::Eight,
            PixelFormat::Yuv444,
        ),
        (
            (64usize, "6", 320u32, 128u32),
            BitDepth::Ten,
            PixelFormat::Yuv444,
        ),
        (
            (128usize, "7", 640u32, 256u32),
            BitDepth::Eight,
            PixelFormat::Yuv420,
        ),
    ] {
        let cfg = bru_intrabc_config(w, h, max_log2, depth, chroma, 1);
        let frames = bru_intrabc_frames(&cfg, sb_size);
        let units = encode_units(&cfg, frames);
        let splot = decode(&units.concat());
        let avm = avm_decode(
            &avmdec,
            &units,
            (w, h),
            depth,
            &format!("bru-ibc-sb{sb_size}-{depth:?}"),
        );
        assert_same_samples(
            &splot,
            &avm,
            &format!("bru-ibc-sb{sb_size} {depth:?} {chroma:?}"),
        );
    }
}

fn check_lossy_metrics<T: ReconSample>(max: u16, shift: u8) {
    let sample = |v| T::try_from_u16(v).unwrap();
    let stride = 263;
    let src: Vec<_> = (0..stride * 19)
        .map(|i| sample(((i * 73 + 17) as u16) & max))
        .collect();
    let pred: Vec<_> = (0..stride * 19)
        .map(|i| sample(if i % 7 < 3 { max } else { 0 }))
        .collect();
    let be = crate::test_simd_backend();
    for (w, h) in [
        (1, 1),
        (2, 3),
        (7, 8),
        (8, 9),
        (9, 2),
        (15, 15),
        (16, 16),
        (23, 8),
        (24, 17),
        (25, 9),
        (33, 16),
        (255, 17),
        (256, 16),
    ] {
        let view = |s| PlaneSlice::from_strided(s, stride, w + 3, h + 1).unwrap();
        let planes = [(view(&src), view(&pred))];
        let mut sse = 0u64;
        let mut peak = 0u64;
        for y in (0..h).step_by(8) {
            for x in (0..w).step_by(8) {
                let mut sum = 0u64;
                let mut count = 0u64;
                for row in y..h.min(y + 8) {
                    for col in x..w.min(x + 8) {
                        let i = (row + 1) * stride + col + 3;
                        let d = u64::from(src[i].to_u16().abs_diff(pred[i].to_u16()));
                        sse += d * d;
                        sum += d;
                        count += 1;
                    }
                }
                peak = peak.max(sum * (64 >> shift) / count);
            }
        }
        let m = crate::kernels::encode_simd!(Some(be), simd => {
            sb_lossy_metrics(simd, &planes, (3, 1, 259, 257), (0, 0), shift)
        });
        assert_eq!(
            (m.sse_8, m.area, m.peak_sub_q6),
            (sse >> (2 * shift), (w * h) as u64, peak),
            "{w}x{h}"
        );
    }
}

#[test]
fn lossy_metrics_preserve_partial_eight_by_eight_sums() {
    check_lossy_metrics::<u8>(255, 0);
    check_lossy_metrics::<u16>(1023, 2);
}
