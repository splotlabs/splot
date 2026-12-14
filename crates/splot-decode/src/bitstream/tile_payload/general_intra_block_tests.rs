// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::bitstream::tile_payload::symbol_decoder;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol};
use splot_core::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::tables::conversion::{
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, TX_HEIGHT, TX_WIDTH,
};

use super::super::cdf::{FrameCdfSubset, TileCdfSelector as S};
use super::super::encode_symbol_sequence;
use super::super::intra_joint_modes::IntraFacts;
use super::super::partition_traversal::tests::make_work_unit as make_test_work_unit;
use super::*;

use GeneralIntraChromaBlockMode as ChromaMode;
use GeneralIntraChromaModeContext as ChromaCtx;
use GeneralIntraChromaToolConfig as Tools;

const BLOCK_16X16: usize = 6;
const BLOCK_8X8: usize = 3;
const BLOCK_32X16: usize = 8;
const BLOCK_64X64: usize = 12;
const BLOCK_4X16: usize = 19;
const TX_4X4: usize = 0;
const TX_16X16: usize = 2;
const TX_32X32: usize = 3;
const SB_N4: usize = 16;
const PAYLOAD: [u8; 2] = [0x12, 0xFB];

fn make_work_unit(payload: &[u8]) -> DecodeTileWorkUnit {
    make_test_work_unit(payload, CdfUpdateMode::Disabled)
}

fn dec(payload: &[u8]) -> SymbolDecoder<'_> {
    symbol_decoder(payload, ByteOffset::new(0), CdfUpdateMode::Disabled)
}

fn symbols_at_block_start(payload: &[u8]) -> SymbolDecoder<'_> {
    let mut symbols = dec(payload);
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    cdfs.with_row_mut(
        S::DoSplit {
            plane_start: 0,
            ctx: 15,
        },
        |r| symbols.read_symbol_u16(r),
    )
    .unwrap()
    .unwrap();
    symbols
}

fn joint_mode(value: usize) -> IntraJointMode {
    IntraJointMode::try_new(value).expect("test joint mode")
}

fn mrl(index: u8, secondary: u8) -> MrlSelection {
    MrlSelection::from_symbols(index, Some(secondary)).expect("test MRL")
}

fn block_size(index: usize) -> BlockSize {
    BlockSize::new(index).unwrap()
}

fn empty_edges() -> TileMiSizeState {
    TileMiSizeState::new_for_tile(0..(2 * SB_N4), 0..(2 * SB_N4), block_size(BLOCK_64X64)).unwrap()
}

fn record_luma(facts: &mut TileMiSizeState, (r, c): (usize, usize), n4: usize, luma: IntraFacts) {
    let size = if n4 == 1 { 0 } else { BLOCK_64X64 };
    facts
        .update_luma_block(r, c, block_size(size), Some(luma), None)
        .unwrap();
}

fn luma_facts(joint: IntraJointMode, fsc: u8, use_dip: u8, mrl: MrlSelection) -> IntraFacts {
    IntraFacts::luma(joint, IntraYMode::Dc, 0, fsc, mrl).with_dip(use_dip != 0)
}

fn encode_with(build: impl FnOnce(&mut TileCdfSubset, &mut SymbolEncoder)) -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut enc = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    );
    build(&mut tile, &mut enc);
    enc.finish().unwrap().into_bytes()
}

fn write_syms(tile: &mut TileCdfSubset, enc: &mut SymbolEncoder, seq: &[(S, u8)]) {
    for &(sel, val) in seq {
        tile.with_row_mut(sel, |row| enc.write_symbol_u16(row, Symbol::new(val)))
            .unwrap()
            .unwrap();
    }
}

fn decode_luma<'a>(
    payload: &'a [u8],
    tools: Tools,
    facts: &TileMiSizeState,
    bsize: usize,
    (r, c, w, h): (usize, usize, usize, usize),
    intra_fsc: bool,
) -> (GeneralIntraLumaBlockMode, SymbolDecoder<'a>) {
    let mut wu = make_work_unit(payload);
    let mut sym = dec(payload);
    let luma = decode_general_intra_luma_block_mode_with_fsc_context(
        &mut wu,
        &mut sym,
        tools,
        facts.intra_neighbours(r, c, w, h),
        intra_fsc,
        block_size(bsize),
        w,
        h,
    )
    .unwrap();
    (luma, sym)
}

fn decode_chroma(
    payload: &[u8],
    tools: Tools,
    ctx: ChromaCtx,
    bsize: usize,
    n4: (usize, usize),
) -> (
    Result<ChromaMode, GeneralIntraBlockModeError>,
    SymbolDecoder<'_>,
) {
    let mut wu = make_work_unit(payload);
    let mut sym = dec(payload);
    let res = decode_general_intra_chroma_block_mode(
        &mut wu,
        &mut sym,
        tools,
        ctx,
        IntraYMode::Dc,
        block_size(bsize),
        n4.0,
        n4.1,
    );
    (res, sym)
}

fn decode_modes_at(
    payload: &[u8],
    sym: &mut SymbolDecoder<'_>,
    tools: Tools,
    facts: &TileMiSizeState,
    bsize: usize,
    (r, c, w, h): (usize, usize, usize, usize),
    chroma_n4: Option<(usize, usize)>,
) -> GeneralIntraBlockModes {
    let mut wu = make_work_unit(payload);
    decode_general_intra_block_modes_with_fsc_context(
        &mut wu,
        sym,
        tools,
        facts,
        facts.intra_neighbours(r, c, w, h),
        true,
        0,
        block_size(bsize),
        r,
        c,
        w,
        h,
        chroma_n4,
        8,
    )
    .unwrap()
}

#[test]
fn cfl_allowed_uses_the_chroma_plane_64_sample_limit() {
    let tools = Tools::new(true, false);
    let (t444, t422) = (
        tools.with_chroma_subsampling(0, 0),
        tools.with_chroma_subsampling(1, 0),
    );
    for (cfg, w, h, exp) in [
        (tools, 16, 16, true),
        (tools, 32, 16, true),
        (tools, 32, 32, true),
        (tools, 33, 32, false),
        (tools, 32, 33, false),
        (tools, 64, 32, false),
        (tools, 32, 64, false),
        (t444, 16, 16, true),
        (t444, 17, 16, false),
        (t444, 32, 32, false),
        (t422, 32, 16, true),
        (t422, 32, 17, false),
        (Tools::new(false, false), 16, 16, false),
    ] {
        assert_eq!(cfl_allowed_for_non_lossless(cfg, w, h), exp);
    }
}

#[test]
fn decodes_dc_luma_mode_and_a_chroma_mode_in_spec_order() {
    let mut sym = symbols_at_block_start(&PAYLOAD);
    let modes = decode_modes_at(
        &PAYLOAD,
        &mut sym,
        Tools::disabled(),
        &empty_edges(),
        BLOCK_64X64,
        (0, 0, SB_N4, SB_N4),
        Some((SB_N4, SB_N4)),
    );
    assert_eq!(
        (modes.y_mode, modes.intra_joint_mode),
        (IntraYMode::Dc, IntraJointMode::DC)
    );
    assert!(modes.supported_chroma_mode().is_some());
}

#[test]
fn non_directional_left_neighbour_keeps_ctx_zero_and_decodes() {
    let mut sym = symbols_at_block_start(&PAYLOAD);
    let mut facts = empty_edges();
    record_luma(
        &mut facts,
        (0, 0),
        SB_N4,
        luma_facts(joint_mode(2), 0, 0, MrlSelection::Disabled),
    );
    let modes = decode_modes_at(
        &PAYLOAD,
        &mut sym,
        Tools::disabled(),
        &facts,
        BLOCK_64X64,
        (0, SB_N4, SB_N4, SB_N4),
        Some((SB_N4, SB_N4)),
    );
    assert_eq!(modes.y_mode, IntraYMode::Dc);
}

#[test]
fn directional_neighbour_ctx_reads_with_the_real_context() {
    let mut sym = symbols_at_block_start(&PAYLOAD);
    let before = sym.symbol_count();
    let mut facts = empty_edges();
    record_luma(
        &mut facts,
        (0, 0),
        SB_N4,
        luma_facts(joint_mode(36), 0, 0, MrlSelection::Disabled),
    );
    let modes = decode_modes_at(
        &PAYLOAD,
        &mut sym,
        Tools::disabled(),
        &facts,
        BLOCK_64X64,
        (0, SB_N4, SB_N4, SB_N4),
        Some((SB_N4, SB_N4)),
    );
    assert!(sym.symbol_count() > before && !modes.y_mode.is_directional());
}

#[test]
fn writer_produced_luma_path_truncations_fail_at_exit_without_neighbour_publication() {
    type PathSpec<'a> = (&'a [(S, u8)], Option<u32>);
    let paths: [PathSpec<'_>; 3] = [
        (&[(S::YModeSet, 0), (S::YModeIndex { ctx: 0 }, 0)], None),
        (
            &[
                (S::YModeSet, 0),
                (S::YModeIndex { ctx: 0 }, 7),
                (S::YModeOffset { ctx: 0 }, 0),
            ],
            None,
        ),
        (&[(S::YModeSet, 1)], Some(Y_SECOND_MODE_BITS)),
    ];
    for (seq, lit_bits) in paths {
        let payload = encode_with(|tile, enc| {
            write_syms(tile, enc, seq);
            if let Some(bits) = lit_bits {
                enc.write_literal(0, bits).unwrap();
            }
            enc.write_literal(0, 32).unwrap();
        });
        let truncated = &payload[..1];
        let mut wu = make_work_unit(truncated);
        let mut sym = dec(truncated);
        let facts = empty_edges();
        let before = facts.clone();
        let _ = decode_general_intra_luma_block_mode_with_fsc_context(
            &mut wu,
            &mut sym,
            Tools::disabled(),
            facts.intra_neighbours(0, 0, SB_N4, SB_N4),
            true,
            block_size(BLOCK_64X64),
            SB_N4,
            SB_N4,
        );
        let _ = sym.read_literal(32);
        assert_eq!(facts, before);
        assert!(matches!(
            sym.exit_symbol(),
            Err(CoreError::InvalidSymbolDecoderState { .. })
        ));
    }
}

#[test]
fn directional_luma_mrl_zero_is_consumed_when_mrls_are_enabled() {
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 5),
        (S::MrlIndex { ctx: 0 }, 0),
    ]);
    let (luma, sym) = decode_luma(
        &payload,
        Tools::disabled().with_enable_mrls(true),
        &empty_edges(),
        BLOCK_64X64,
        (0, 0, SB_N4, SB_N4),
        true,
    );
    assert!(luma.y_mode.is_directional());
    assert_eq!(
        (
            luma.mrl,
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (MrlSelection::Disabled, 3, 3)
    );
}

#[test]
fn active_mrl_metadata_is_retained_after_mrl_sec_index_is_consumed() {
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 5),
        (S::MrlIndex { ctx: 0 }, 1),
        (S::MrlSecIndex { ctx: 0 }, 0),
    ]);
    let (luma, sym) = decode_luma(
        &payload,
        Tools::disabled().with_enable_mrls(true),
        &empty_edges(),
        BLOCK_64X64,
        (0, 0, SB_N4, SB_N4),
        true,
    );
    assert_eq!((luma.mrl, sym.symbol_count()), (mrl(1, 0), 4));
}

#[test]
fn active_fsc_mode_metadata_is_retained() {
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 0),
        (
            S::FscMode {
                ctx: 0,
                bsize_group: fsc_bsize_group(block_size(BLOCK_16X16)),
            },
            1,
        ),
    ]);
    let (luma, sym) = decode_luma(
        &payload,
        Tools::disabled().with_enable_idtx_intra(true),
        &empty_edges(),
        BLOCK_16X16,
        (0, 0, 4, 4),
        true,
    );
    assert_eq!(
        (luma.y_mode, luma.fsc_mode, sym.symbol_count()),
        (IntraYMode::Dc, 1, 3)
    );
}

#[test]
fn fsc_size_group_is_total_over_valid_block_sizes() {
    for (index, expected) in FSC_BSIZE_GROUPS.iter().copied().enumerate() {
        assert_eq!(fsc_bsize_group(block_size(index)), expected);
    }
    assert!(BlockSize::new(FSC_BSIZE_GROUPS.len()).is_err());
}

#[test]
fn mixed_region_fsc_mode_uses_inter_context() {
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 0),
        (
            S::FscMode {
                ctx: INTER_FSC_MODE_CONTEXT,
                bsize_group: fsc_bsize_group(block_size(BLOCK_16X16)),
            },
            1,
        ),
    ]);
    let mut facts = empty_edges();
    for pos in [(7, 11), (11, 7)] {
        record_luma(
            &mut facts,
            pos,
            1,
            luma_facts(IntraJointMode::DC, 1, 0, MrlSelection::Disabled),
        );
    }
    let (luma, sym) = decode_luma(
        &payload,
        Tools::disabled().with_enable_idtx_intra(true),
        &facts,
        BLOCK_16X16,
        (8, 8, 4, 4),
        false,
    );
    assert_eq!((luma.fsc_mode, sym.symbol_count()), (1, 3));
}

#[test]
fn inactive_palette_y_mode_is_consumed_after_chroma_mode() {
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 0),
        (S::UvModeCflNotAllowed { ctx: 0 }, 1),
        (S::PaletteYMode, 0),
    ]);
    let mut sym = dec(&payload);
    let modes = decode_modes_at(
        &payload,
        &mut sym,
        Tools::disabled().with_allow_screen_content_tools(true),
        &empty_edges(),
        BLOCK_16X16,
        (0, 0, 4, 4),
        Some((4, 4)),
    );
    assert_eq!(
        (
            modes.y_mode,
            modes.supported_chroma_mode(),
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (IntraYMode::Dc, Some(SupportedChromaMode::Smooth), 4, 4)
    );
}

#[test]
fn active_palette_y_mode_accepts_every_size_symbol() {
    for size_symbol in 0..=(PALETTE_MAX_SIZE as u8 - 2) {
        let palette_size = usize::from(size_symbol) + 2;
        let payload = encode_with(|tile, enc| {
            assert_eq!(
                tile.with_row_mut(S::PaletteYSize, |r| r.len()).unwrap(),
                PALETTE_MAX_SIZE
            );
            write_syms(
                tile,
                enc,
                &[
                    (S::YModeSet, 0),
                    (S::YModeIndex { ctx: 0 }, 0),
                    (S::UvModeCflNotAllowed { ctx: 0 }, 1),
                    (S::PaletteYMode, 1),
                    (S::PaletteYSize, size_symbol),
                ],
            );
            enc.write_literal(10, 8).unwrap();
            enc.write_literal(0, 2).unwrap();
            for _ in 1..palette_size {
                enc.write_literal(0, 5).unwrap();
            }
        });
        let mut sym = dec(&payload);
        let modes = decode_modes_at(
            &payload,
            &mut sym,
            Tools::disabled().with_allow_screen_content_tools(true),
            &empty_edges(),
            BLOCK_16X16,
            (0, 0, 4, 4),
            Some((4, 4)),
        );
        let palette = modes.palette_y().expect("active palette");
        let expected: Vec<_> = (10..10 + palette_size as u16).collect();
        assert_eq!(
            (
                palette.size(),
                &palette.colors()[..palette_size],
                sym.symbol_count()
            ),
            (
                palette_size,
                expected.as_slice(),
                (10 + 5 * palette_size) as u64
            )
        );
    }
}

#[test]
fn active_dip_mode_info_reads_flag_transpose_and_mode_after_palette() {
    let payload = encode_with(|tile, enc| {
        write_syms(
            tile,
            enc,
            &[
                (S::YModeSet, 0),
                (S::YModeIndex { ctx: 0 }, 0),
                (S::UvModeCflNotAllowed { ctx: 0 }, 0),
                (S::UseDip { ctx: 2 }, 1),
            ],
        );
        enc.write_literal(1, 1).unwrap();
        write_syms(tile, enc, &[(S::DipMode, 5)]);
    });
    let mut sym = dec(&payload);
    let mut facts = empty_edges();
    for pos in [(7, 11), (11, 7)] {
        record_luma(
            &mut facts,
            pos,
            1,
            luma_facts(IntraJointMode::DC, 0, 1, MrlSelection::Disabled),
        );
    }
    let modes = decode_modes_at(
        &payload,
        &mut sym,
        Tools::disabled().with_enable_dip(true),
        &facts,
        BLOCK_16X16,
        (8, 8, 4, 4),
        Some((4, 4)),
    );
    assert_eq!(
        (
            modes.uses_active_dip(),
            modes.use_dip,
            modes.dip_transpose,
            modes.dip_mode,
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (true, 1, 1, 5, 6, 6)
    );
}

#[test]
fn luma_only_mode_sequence_skips_chroma_before_dip() {
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 0),
        (S::UseDip { ctx: 0 }, 0),
    ]);
    let mut sym = dec(&payload);
    let modes = decode_modes_at(
        &payload,
        &mut sym,
        Tools::disabled().with_enable_dip(true),
        &empty_edges(),
        BLOCK_16X16,
        (0, 0, 4, 4),
        None,
    );
    assert_eq!(
        (
            modes.y_mode,
            modes.chroma(),
            modes.uses_active_dip(),
            sym.finish().unwrap().symbol_count
        ),
        (IntraYMode::Dc, None, false, 3)
    );
}

#[test]
fn mrl_symbols_use_retained_neighbour_contexts() {
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 5),
        (S::MrlIndex { ctx: 2 }, 1),
        (S::MrlSecIndex { ctx: 1 }, 1),
    ]);
    let mut facts = empty_edges();
    record_luma(
        &mut facts,
        (7, 11),
        1,
        luma_facts(IntraJointMode::DC, 0, 0, mrl(1, 1)),
    );
    record_luma(
        &mut facts,
        (11, 7),
        1,
        luma_facts(IntraJointMode::DC, 0, 0, mrl(1, 0)),
    );
    let (luma, sym) = decode_luma(
        &payload,
        Tools::disabled().with_enable_mrls(true),
        &facts,
        BLOCK_16X16,
        (8, 8, 4, 4),
        true,
    );
    assert_eq!((luma.mrl, sym.symbol_count()), (mrl(1, 1), 4));
}

#[test]
fn mhccp_allowed_follows_the_chroma_plane_bounds() {
    let mhccp = Tools::new(false, true);
    let (m444, m422) = (
        mhccp.with_chroma_subsampling(0, 0),
        mhccp.with_chroma_subsampling(1, 0),
    );
    for (cfg, w, h, exp) in [
        (mhccp, 4, 4, true),
        (mhccp, 16, 16, true),
        (mhccp, 2, 2, false),
        (mhccp, 17, 16, false),
        (Tools::disabled(), 4, 4, false),
        (m444, 2, 2, true),
        (m444, 1, 1, false),
        (m444, 8, 8, true),
        (m444, 9, 8, false),
        (m422, 2, 2, true),
        (m422, 16, 8, true),
        (m422, 16, 9, false),
    ] {
        assert_eq!(mhccp_allowed_for_non_lossless(cfg, w, h), exp);
    }
}

#[test]
fn active_cfl_chroma_mode_returns_typed_uv_cfl_pred() {
    let payload = encode_symbol_sequence(&[(S::IsCfl { ctx: 0 }, 1), (S::CflIndex, 1)]);
    let (res, sym) = decode_chroma(
        &payload,
        Tools::new(true, false),
        ChromaCtx::shared_or_non_sdp(0),
        BLOCK_64X64,
        (SB_N4, SB_N4),
    );
    let mode = res.unwrap();
    assert_eq!(
        (
            mode.coeff_uv_mode(),
            mode,
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (
            usize::from(UV_CFL_PRED_MODE),
            ChromaMode::Cfl(CflParams::DerivedAlpha),
            2,
            2
        )
    );
}

#[test]
fn active_mhccp_chroma_mode_is_admitted_when_cfl_is_disabled() {
    let size_group = cfl_mh_dir_size_group(block_size(BLOCK_16X16));
    for (symbol, direction) in [
        (0, CflMultiDirection::Direct),
        (1, CflMultiDirection::Above),
        (2, CflMultiDirection::Left),
    ] {
        let payload = encode_symbol_sequence(&[
            (S::IsCfl { ctx: 0 }, 1),
            (S::CflMhDir { size_group }, symbol),
        ]);
        let (res, sym) = decode_chroma(
            &payload,
            Tools::new(false, true),
            ChromaCtx::shared_or_non_sdp(0),
            BLOCK_16X16,
            (4, 4),
        );
        assert_eq!(
            (
                res.unwrap(),
                sym.symbol_count(),
                sym.finish().unwrap().symbol_count
            ),
            (ChromaMode::Cfl(CflParams::Multi { direction }), 2, 2)
        );
    }
}

#[test]
fn shared_chroma_mhccp_dir_uses_luma_syntax_block_size() {
    let syntax_sg = cfl_mh_dir_size_group(block_size(BLOCK_4X16));
    assert_ne!(syntax_sg, cfl_mh_dir_size_group(block_size(BLOCK_32X16)));
    let payload = encode_symbol_sequence(&[
        (S::YModeSet, 0),
        (S::YModeIndex { ctx: 0 }, 0),
        (S::IsCfl { ctx: 0 }, 1),
        (
            S::CflMhDir {
                size_group: syntax_sg,
            },
            2,
        ),
    ]);
    let mut sym = dec(&payload);
    let modes = decode_modes_at(
        &payload,
        &mut sym,
        Tools::new(false, true),
        &empty_edges(),
        BLOCK_4X16,
        (0, 15, 1, 4),
        Some((8, 4)),
    );
    assert_eq!(
        (
            modes.chroma(),
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (
            Some(ChromaMode::Cfl(CflParams::Multi {
                direction: CflMultiDirection::Left
            })),
            4,
            4
        )
    );
}

#[test]
fn sdp_chroma_part_cfl_disallowed_reads_uv_mode_without_is_cfl() {
    let payload = encode_symbol_sequence(&[(S::UvModeCflNotAllowed { ctx: 0 }, 0)]);
    let (res, sym) = decode_chroma(
        &payload,
        Tools::new(true, true),
        ChromaCtx::sdp_chroma_part(false, 0),
        BLOCK_64X64,
        (SB_N4, SB_N4),
    );
    assert_eq!(
        (
            res.unwrap().supported_chroma_mode(),
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (Some(SupportedChromaMode::Dc), 1, 1)
    );
}

#[test]
fn undefined_uv_mode_indices_are_rejected_after_complete_syntax() {
    for uv_mode_idx in [6u8, 7] {
        let payload = encode_with(|tile, enc| {
            write_syms(
                tile,
                enc,
                &[(S::UvModeCflNotAllowed { ctx: 0 }, CHROMA_MODE_COUNT - 1)],
            );
            enc.write_literal(u32::from(uv_mode_idx), UV_MODE_IDX_BITS)
                .unwrap();
        });
        let (res, sym) = decode_chroma(
            &payload,
            Tools::disabled(),
            ChromaCtx::shared_or_non_sdp(0),
            BLOCK_64X64,
            (SB_N4, SB_N4),
        );
        assert!(matches!(
            res.unwrap_err(),
            GeneralIntraBlockModeError::InvalidUvMode { uv_mode } if uv_mode == CHROMA_MODE_COUNT - 1 + uv_mode_idx
        ));
        assert_eq!(
            (sym.symbol_count(), sym.finish().unwrap().symbol_count),
            (4, 4)
        );
    }
}

#[test]
fn lossless_chroma_cfl_gate_uses_subsampled_plane_size() {
    let yuv420 = Tools::new(true, true).with_lossless(true);
    let yuv444 = yuv420.with_chroma_subsampling(0, 0);
    for (cfg, w, h, exp) in [
        (yuv420, 2, 2, true),
        (yuv420, 1, 2, true),
        (yuv420, 4, 2, false),
        (yuv444, 1, 1, true),
        (yuv444, 2, 2, false),
    ] {
        assert_eq!(lossless_chroma_plane_is_4x4(cfg, w, h), exp);
    }
}

#[test]
fn lossless_420_chroma_4x4_reads_cfl_and_mhccp_syntax() {
    let size_group = cfl_mh_dir_size_group(block_size(BLOCK_8X8));
    let payload = encode_symbol_sequence(&[
        (S::UseDpcmUv, 0),
        (S::IsCfl { ctx: 0 }, 1),
        (S::CflMhccp, 1),
        (S::CflMhDir { size_group }, 2),
    ]);
    let (res, sym) = decode_chroma(
        &payload,
        Tools::new(true, true).with_lossless(true),
        ChromaCtx::shared_or_non_sdp(0),
        BLOCK_8X8,
        (2, 2),
    );
    assert_eq!(
        (
            res.unwrap(),
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (
            ChromaMode::Cfl(CflParams::Multi {
                direction: CflMultiDirection::Left
            }),
            4,
            4
        )
    );
}

#[test]
fn lossless_chroma_non_4x4_plane_reads_uv_mode_without_is_cfl() {
    let payload =
        encode_symbol_sequence(&[(S::UseDpcmUv, 0), (S::UvModeCflNotAllowed { ctx: 0 }, 0)]);
    for (tools, bsize, n4) in [
        (
            Tools::new(true, true).with_lossless(true),
            BLOCK_16X16,
            (4, 4),
        ),
        (
            Tools::new(true, true)
                .with_chroma_subsampling(0, 0)
                .with_lossless(true),
            BLOCK_8X8,
            (2, 2),
        ),
    ] {
        let (res, sym) = decode_chroma(&payload, tools, ChromaCtx::shared_or_non_sdp(0), bsize, n4);
        assert_eq!(
            (
                res.unwrap().supported_chroma_mode(),
                sym.symbol_count(),
                sym.finish().unwrap().symbol_count
            ),
            (Some(SupportedChromaMode::Dc), 2, 2)
        );
    }
}

#[test]
fn chroma_dpcm_modes_resolve_direction_and_coeff_mode() {
    let luma = GeneralIntraLumaBlockMode {
        y_mode: IntraYMode::Dc,
        angle_delta_y: 0,
        intra_joint_mode: IntraJointMode::DC,
        mrl: MrlSelection::Disabled,
        fsc_mode: 0,
        use_dip: 0,
        dip_transpose: 0,
        dip_mode: 0,
        use_dpcm_y: 0,
        dpcm_mode_y: 0,
    };
    for (sym, mode, coeff_uv_mode, dpcm) in [
        (
            0,
            SupportedChromaMode::Vertical,
            DPCM_VERTICAL_UV_MODE,
            DpcmDirection::Vertical,
        ),
        (
            1,
            SupportedChromaMode::Horizontal,
            DPCM_HORIZONTAL_UV_MODE,
            DpcmDirection::Horizontal,
        ),
    ] {
        let got = ChromaMode::dpcm(sym);
        assert_eq!(
            got,
            ChromaMode::Prediction {
                mode,
                coeff_uv_mode,
                dpcm: Some(dpcm)
            }
        );
        let combined = GeneralIntraBlockModes::from_luma_chroma_palette(luma, got, None);
        assert_eq!(
            (combined.chroma(), combined.supported_chroma_mode()),
            (Some(got), Some(mode))
        );
    }
}

#[test]
fn read_cfl_alphas_consumes_explicit_sign_and_alpha_contexts() {
    let payload = encode_symbol_sequence(&[
        (S::CflIndex, CFL_EXPLICIT),
        (S::CflSign, 7),
        (S::CflAlpha { ctx: 5 }, 3),
        (S::CflAlpha { ctx: 5 }, 4),
    ]);
    let mut wu = make_work_unit(&payload);
    let mut sym = dec(&payload);
    let params = read_cfl_alphas(
        &mut wu,
        &mut sym,
        Tools::new(true, false),
        block_size(BLOCK_64X64),
        SB_N4,
        SB_N4,
    )
    .unwrap();
    assert_eq!(
        (
            params,
            sym.symbol_count(),
            sym.finish().unwrap().symbol_count
        ),
        (
            CflParams::Explicit {
                alpha_u: 4,
                alpha_v: 5
            },
            4,
            4
        )
    );
}

#[test]
fn read_cfl_alphas_empty_payload_fails_exit_symbol_validation() {
    let mut wu = make_work_unit(&[]);
    let mut sym = dec(&[]);
    read_cfl_alphas(
        &mut wu,
        &mut sym,
        Tools::new(true, false),
        block_size(BLOCK_64X64),
        SB_N4,
        SB_N4,
    )
    .unwrap();
    assert!(sym.finish().is_err());
}

#[test]
fn cfl_alpha_contexts_match_spec_tables() {
    let u_ctx: Vec<_> = (0..=7)
        .filter(|&s| (s + 1) / 3 != CFL_SIGN_ZERO)
        .map(|s| (s, cfl_alpha_u_ctx((s + 1) / 3, (s + 1) % 3)))
        .collect();
    let v_ctx: Vec<_> = (0..=7)
        .filter(|&s| (s + 1) % 3 != CFL_SIGN_ZERO)
        .map(|s| (s, cfl_alpha_v_ctx((s + 1) / 3, (s + 1) % 3)))
        .collect();
    assert_eq!(u_ctx, [(2, 0), (3, 1), (4, 2), (5, 3), (6, 4), (7, 5)]);
    assert_eq!(v_ctx, [(0, 0), (1, 3), (3, 1), (4, 4), (6, 2), (7, 5)]);
}

#[test]
fn cfl_mh_dir_size_group_is_total_over_valid_block_sizes() {
    for (index, expected) in SIZE_GROUP.iter().copied().enumerate() {
        assert_eq!(
            cfl_mh_dir_size_group(block_size(index)),
            usize::try_from(expected).unwrap()
        );
    }
    assert!(BlockSize::new(SIZE_GROUP.len()).is_err());
}

fn read_encoded_lossless_tx_size(
    bsize: usize,
    is_inter: bool,
    symbol: u8,
    fsc: bool,
    allow: bool,
) -> (usize, u64) {
    let bs = block_size(bsize);
    let payload = encode_symbol_sequence(&[(
        S::LosslessTxSize {
            size_group: lossless_tx_size_group(bs),
            is_inter: usize::from(is_inter),
        },
        symbol,
    )]);
    let mut wu = make_work_unit(&payload);
    let mut sym = dec(&payload);
    let tx = read_lossless_tx_size(&mut wu, &mut sym, bs, fsc, allow, is_inter).unwrap();
    (tx, sym.symbol_count())
}

#[test]
fn lossless_luma_tx_size_reads_selected_large_transform() {
    assert_eq!(
        read_encoded_lossless_tx_size(BLOCK_16X16, false, 1, true, true),
        (TX_16X16, 1)
    );
}

#[test]
fn lossless_luma_tx_size_zero_keeps_4x4_transform() {
    assert_eq!(
        read_encoded_lossless_tx_size(BLOCK_16X16, false, 0, true, true),
        (TX_4X4, 1)
    );
}

#[test]
fn lossless_inter_tx_size_reads_selected_large_transform_without_fsc() {
    assert_eq!(
        read_encoded_lossless_tx_size(BLOCK_16X16, true, 1, false, true),
        (TX_16X16, 1)
    );
}

#[test]
fn lossless_luma_tx_size_skips_intra_non_fsc() {
    let mut wu = make_work_unit(&[]);
    let mut sym = dec(&[]);
    assert_eq!(
        read_lossless_luma_tx_size(&mut wu, &mut sym, block_size(BLOCK_16X16), false, true)
            .unwrap(),
        TX_4X4
    );
    assert_eq!(sym.symbol_count(), 0);
}

#[test]
fn lossless_luma_tx_size_caps_large_blocks_to_32x32() {
    assert_eq!(
        read_encoded_lossless_tx_size(BLOCK_64X64, false, 1, true, true),
        (TX_32X32, 1)
    );
}

#[test]
fn lossless_tx_size_mapping_is_total_over_valid_block_sizes() {
    for index in 0..SIZE_GROUP.len() {
        let bs = block_size(index);
        assert_eq!(lossless_tx_size_group(bs), SIZE_GROUP[index] as usize);
        let tx = lossless_max_tx_size(bs);
        assert_eq!(
            (TX_WIDTH[tx] as usize, TX_HEIGHT[tx] as usize),
            (
                (NUM_4X4_BLOCKS_WIDE[index] as usize * 4).min(32),
                (NUM_4X4_BLOCKS_HIGH[index] as usize * 4).min(32)
            )
        );
    }
    assert!(BlockSize::new(SIZE_GROUP.len()).is_err());
}
