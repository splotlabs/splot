// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::bitstream::tile_payload::symbol_decoder;
use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoder};

use super::*;
use crate::bitstream::tile_payload::{FrameCdfSubset, TileCdfSelector, TileCdfSubset};

fn encode_symbol(
    tile: &mut TileCdfSubset,
    encoder: &mut SymbolEncoder,
    selector: TileCdfSelector,
    value: u8,
) {
    tile.with_row_mut(selector, |row| {
        encoder.write_symbol_u16(row, Symbol::new(value))
    })
    .unwrap()
    .unwrap();
}

fn default_input() -> CompoundParseInput {
    CompoundParseInput {
        num_total_refs: 2,
        num_same_ref_compound: 0,
        ref_counts: 0,
        ref_distance_nonnegative: [true; MAX_REFS_PER_FRAME],
    }
}

fn read_compound_average_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    input: CompoundParseInput,
    is_joint_ctx: usize,
) -> Result<CompoundBlockSyntax> {
    let pair = read_compound_reference_pair(cdfs, symbols, input)?;
    Ok(read_compound_mode_syntax(
        cdfs,
        symbols,
        pair,
        0,
        is_joint_ctx,
    ))
}

#[test]
fn compound_average_syntax_roundtrips_through_symbol_encoder() {
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::IsJoint { ctx: 1 },
        0,
    );
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
        COMPOUND_MODE_NEAR_NEARMV,
    );
    let bytes = encoder.finish().unwrap().into_bytes();

    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let syntax =
        read_compound_average_syntax(&mut dec_tile, &mut symbols, default_input(), 1).unwrap();

    assert_eq!(
        syntax,
        CompoundBlockSyntax {
            y_mode: CompoundMode::NearNear,
            use_optflow: false,
            ref_frame0: 0,
            ref_frame1: 1,
            mv0: MotionVector::ZERO,
            mv1: MotionVector::ZERO,
        }
    );
    symbols.exit_symbol().unwrap();
    for selector in [
        TileCdfSelector::IsJoint { ctx: 1 },
        TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
    ] {
        assert_eq!(
            enc_tile.with_row_mut(selector, |row| row.to_vec()).unwrap(),
            dec_tile.with_row_mut(selector, |row| row.to_vec()).unwrap()
        );
    }
}

#[test]
fn non_joint_new_mv_modes_roundtrip_through_symbol_encoder() {
    for (mode, y_mode) in [
        (COMPOUND_MODE_NEAR_NEWMV, CompoundMode::NearNew),
        (COMPOUND_MODE_NEW_NEARMV, CompoundMode::NewNear),
        (COMPOUND_MODE_NEW_NEWMV, CompoundMode::NewNew),
    ] {
        let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut encoder = SymbolEncoder::new();
        encode_symbol(
            &mut enc_tile,
            &mut encoder,
            TileCdfSelector::IsJoint { ctx: 1 },
            0,
        );
        encode_symbol(
            &mut enc_tile,
            &mut encoder,
            TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
            mode,
        );
        let bytes = encoder.finish().unwrap().into_bytes();

        let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
        let syntax =
            read_compound_average_syntax(&mut dec_tile, &mut symbols, default_input(), 1).unwrap();

        assert_eq!(syntax.y_mode, y_mode);
        symbols.exit_symbol().unwrap();
    }
}

#[test]
fn compound_opfl_modes_use_opfl_amvd_contexts() {
    assert_eq!(CompoundMode::NearNew.use_amvd_index(false), Some(0));
    assert_eq!(CompoundMode::NearNew.use_amvd_index(true), Some(2));
    assert_eq!(CompoundMode::NewNear.use_amvd_index(false), Some(1));
    assert_eq!(CompoundMode::NewNear.use_amvd_index(true), Some(3));
    assert_eq!(CompoundMode::JointNew.use_amvd_index(false), Some(5));
    assert_eq!(CompoundMode::JointNew.use_amvd_index(true), Some(6));
    assert_eq!(CompoundMode::NewNew.use_amvd_index(false), Some(7));
    assert_eq!(CompoundMode::NewNew.use_amvd_index(true), Some(8));
    assert_eq!(CompoundMode::NearNear.use_amvd_index(true), None);
    assert_eq!(CompoundMode::GlobalGlobal.use_amvd_index(true), None);
}

#[test]
fn compound_mode_predicates_keep_per_list_roles() {
    let cases = [
        (CompoundMode::NearNear, true, false, false),
        (CompoundMode::NearNew, true, false, true),
        (CompoundMode::NewNear, false, true, false),
        (CompoundMode::GlobalGlobal, false, false, false),
        (CompoundMode::JointNew, false, true, false),
        (CompoundMode::NewNew, false, true, true),
    ];

    for (mode, second_drl, list0_newmv, list1_newmv) in cases {
        assert_eq!(mode.has_second_drl(), second_drl, "{mode:?}");
        assert_eq!(mode.list0_is_newmv(), list0_newmv, "{mode:?}");
        assert_eq!(mode.list1_is_newmv(), list1_newmv, "{mode:?}");
    }
}

#[test]
fn compound_average_reads_is_joint_context_zero() {
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::IsJoint { ctx: 0 },
        0,
    );
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
        COMPOUND_MODE_NEAR_NEARMV,
    );
    let bytes = encoder.finish().unwrap().into_bytes();

    let input = default_input();
    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let syntax = read_compound_average_syntax(&mut dec_tile, &mut symbols, input, 0).unwrap();

    assert_eq!(syntax.y_mode, CompoundMode::NearNear);
    symbols.exit_symbol().unwrap();
    for selector in [
        TileCdfSelector::IsJoint { ctx: 0 },
        TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
    ] {
        assert_eq!(
            enc_tile.with_row_mut(selector, |row| row.to_vec()).unwrap(),
            dec_tile.with_row_mut(selector, |row| row.to_vec()).unwrap()
        );
    }
}

#[test]
fn compound_average_reads_same_ref_compound_ref_symbols() {
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompRef0 { ctx: 1, ref_idx: 0 },
        1,
    );
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompRef1 {
            ctx: 1,
            bit_type: 0,
            ref_idx: 0,
        },
        0,
    );
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::IsJoint { ctx: 1 },
        0,
    );
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
        COMPOUND_MODE_NEAR_NEARMV,
    );
    let bytes = encoder.finish().unwrap().into_bytes();

    let mut input = default_input();
    input.num_same_ref_compound = 2;
    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let syntax = read_compound_average_syntax(&mut dec_tile, &mut symbols, input, 1).unwrap();

    assert_eq!(syntax.ref_frame0, 0);
    assert_eq!(syntax.ref_frame1, 1);
    symbols.exit_symbol().unwrap();
    for selector in [
        TileCdfSelector::CompRef0 { ctx: 1, ref_idx: 0 },
        TileCdfSelector::CompRef1 {
            ctx: 1,
            bit_type: 0,
            ref_idx: 0,
        },
    ] {
        assert_eq!(
            enc_tile.with_row_mut(selector, |row| row.to_vec()).unwrap(),
            dec_tile.with_row_mut(selector, |row| row.to_vec()).unwrap()
        );
    }
}

#[test]
fn compound_reference_pair_roundtrips_three_ranked_refs() {
    let selectors = [
        (TileCdfSelector::CompRef0 { ctx: 1, ref_idx: 0 }, 1),
        (
            TileCdfSelector::CompRef1 {
                ctx: 1,
                bit_type: 0,
                ref_idx: 0,
            },
            0,
        ),
        (
            TileCdfSelector::CompRef1 {
                ctx: 1,
                bit_type: 0,
                ref_idx: 1,
            },
            1,
        ),
    ];
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    for (selector, value) in selectors {
        encode_symbol(&mut enc_tile, &mut encoder, selector, value);
    }
    let bytes = encoder.finish().unwrap().into_bytes();

    let mut input = default_input();
    input.num_total_refs = 3;
    input.num_same_ref_compound = 2;
    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let pair = read_compound_reference_pair(&mut dec_tile, &mut symbols, input).unwrap();

    assert_eq!(pair, (0, 1));
    symbols.exit_symbol().unwrap();
    for (selector, _) in selectors {
        assert_eq!(
            enc_tile.with_row_mut(selector, |row| row.to_vec()).unwrap(),
            dec_tile.with_row_mut(selector, |row| row.to_vec()).unwrap()
        );
    }
}

#[test]
fn compound_average_reads_same_reference_mode_symbol() {
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompoundModeSameRefs { ctx: 0 },
        COMPOUND_MODE_NEAR_NEARMV,
    );
    let bytes = encoder.finish().unwrap().into_bytes();

    let mut input = default_input();
    input.num_total_refs = 1;
    input.num_same_ref_compound = 2;
    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let syntax = read_compound_average_syntax(&mut dec_tile, &mut symbols, input, 1).unwrap();

    assert_eq!(syntax.ref_frame0, 0);
    assert_eq!(syntax.ref_frame1, 0);
    symbols.exit_symbol().unwrap();
    assert_eq!(
        enc_tile
            .with_row_mut(TileCdfSelector::CompoundModeSameRefs { ctx: 0 }, |row| row
                .to_vec())
            .unwrap(),
        dec_tile
            .with_row_mut(TileCdfSelector::CompoundModeSameRefs { ctx: 0 }, |row| row
                .to_vec())
            .unwrap()
    );
}

#[test]
fn same_reference_compound_mode_mapping_is_complete() {
    for (symbol, expected) in [
        (COMPOUND_MODE_NEAR_NEARMV, CompoundMode::NearNear),
        (COMPOUND_MODE_NEAR_NEWMV, CompoundMode::NearNew),
        (
            COMPOUND_MODE_SAME_REF_GLOBAL_GLOBALMV,
            CompoundMode::GlobalGlobal,
        ),
        (3, CompoundMode::NewNew),
    ] {
        let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut encoder = SymbolEncoder::new();
        encode_symbol(
            &mut enc_tile,
            &mut encoder,
            TileCdfSelector::CompoundModeSameRefs { ctx: 0 },
            symbol,
        );
        let bytes = encoder.finish().unwrap().into_bytes();
        let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);

        let syntax = read_compound_mode_syntax(&mut dec_tile, &mut symbols, (0, 0), 0, 0);

        assert_eq!(syntax.y_mode, expected, "symbol {symbol}");
        assert_eq!([syntax.ref_frame0, syntax.ref_frame1], [0, 0]);
        assert_eq!([syntax.mv0, syntax.mv1], [MotionVector::ZERO; 2]);
        assert!(!syntax.use_optflow);
        symbols.exit_symbol().unwrap();
        assert_eq!(
            enc_tile
                .with_row_mut(TileCdfSelector::CompoundModeSameRefs { ctx: 0 }, |row| row
                    .to_vec())
                .unwrap(),
            dec_tile
                .with_row_mut(TileCdfSelector::CompoundModeSameRefs { ctx: 0 }, |row| row
                    .to_vec())
                .unwrap()
        );
    }
}

#[test]
fn compound_average_accepts_joint_mode_without_non_joint_symbol() {
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::IsJoint { ctx: 1 },
        1,
    );
    let bytes = encoder.finish().unwrap().into_bytes();

    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let syntax =
        read_compound_average_syntax(&mut dec_tile, &mut symbols, default_input(), 1).unwrap();

    assert_eq!(syntax.y_mode, CompoundMode::JointNew);
    assert_eq!(syntax.ref_frame0, 0);
    assert_eq!(syntax.ref_frame1, 1);
    symbols.exit_symbol().unwrap();
}

#[test]
fn compound_average_reads_global_global_mode() {
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::IsJoint { ctx: 1 },
        0,
    );
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
        3,
    );
    let bytes = encoder.finish().unwrap().into_bytes();

    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let syntax =
        read_compound_average_syntax(&mut dec_tile, &mut symbols, default_input(), 1).unwrap();

    assert_eq!(syntax.y_mode, CompoundMode::GlobalGlobal);
    assert_eq!([syntax.mv0, syntax.mv1], [MotionVector::ZERO; 2]);
    symbols.exit_symbol().unwrap();
}

#[test]
fn compound_average_does_not_gate_residual_geometry_before_reading_symbols() {
    let mut enc_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::new();
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::IsJoint { ctx: 1 },
        0,
    );
    encode_symbol(
        &mut enc_tile,
        &mut encoder,
        TileCdfSelector::CompoundModeNonJoint { ctx: 0 },
        COMPOUND_MODE_NEAR_NEARMV,
    );
    let bytes = encoder.finish().unwrap().into_bytes();

    let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let before = symbols.symbol_count();
    let result = read_compound_average_syntax(&mut dec_tile, &mut symbols, default_input(), 1);

    assert!(result.is_ok());
    assert!(symbols.symbol_count() > before);
}
