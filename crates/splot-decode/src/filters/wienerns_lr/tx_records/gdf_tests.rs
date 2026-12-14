// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::symbol::{CdfUpdateMode, SymbolDecoderConfig};

use super::*;
use crate::bitstream::tile_payload::{
    FrameCdfSubset, encode_symbol_sequence, make_test_work_unit_at,
};

#[test]
fn gdf_state_inactive_unvisited_read_and_tile_merge() {
    let inactive = GdfState::default();
    assert!(!inactive.active && inactive.into_grid().unwrap().is_none());

    let unvisited = GdfState {
        active: true,
        block_size: 64,
        gdf_size4_mask: 15,
        gdf_size4_shift: 4,
        window: UnitWindow::frame(1, 1),
        values: vec![2],
    };
    assert!(unvisited.into_grid().is_err());

    let mut frame = GdfState {
        active: true,
        block_size: 64,
        gdf_size4_mask: 15,
        gdf_size4_shift: 4,
        window: UnitWindow::frame(1, 2),
        values: vec![2; 2],
    };
    let mut left = frame.for_tile(0..16, 0..16, None).unwrap();
    let mut right = frame.for_tile(0..16, 16..32, None).unwrap();
    let payload =
        encode_symbol_sequence(&[(TileCdfSelector::UseGdf, 1), (TileCdfSelector::UseGdf, 0)]);
    let mut wu = make_test_work_unit_at(&payload, CdfUpdateMode::Disabled, 0..16, 0..32);
    let mut syms = SymbolDecoder::with_base_and_config(
        &payload,
        ByteOffset::new(0),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();
    left.read_unit(&mut wu, &mut syms, (0, 0), ByteOffset::new(0))
        .unwrap();
    right
        .read_unit(&mut wu, &mut syms, (0, 1), ByteOffset::new(0))
        .unwrap();
    assert_eq!(syms.symbol_count(), 2);
    frame.merge_tile(&left, 0..16, 0..16).unwrap();
    frame.merge_tile(&right, 0..16, 16..32).unwrap();
    assert_eq!(frame.values, [1, 0]);
}

#[test]
fn multi_block_bru_leaf_gdf_and_ccso_reads_stay_entropy_synchronized() {
    use crate::bitstream::tile_payload::{
        DecodeBlockFrontier, DecodeTileWorkUnit, GeneralIntraLeafMode,
        GeneralIntraMultiblockCursor, LeafDecoder, LeafNeighbours, TileTraversalStorage,
    };
    use crate::filters::wienerns_lr::tx_records::ccso::CcsoState;
    use crate::prediction::inter::test_support::fixture_sequence_and_key_core;
    use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
    use splot_core::symbol::Symbol;

    struct SyncDecoder {
        gdf: GdfState,
        ccso: CcsoState,
        visited: Vec<bool>,
    }

    impl<'payload> LeafDecoder<'payload> for SyncDecoder {
        type Command = ();
        type Error = crate::DecodeError;

        fn decode_leaf(
            &mut self,
            work_unit: &mut DecodeTileWorkUnit,
            symbols: &mut SymbolDecoder<'payload>,
            frontier: &DecodeBlockFrontier,
            _neighbours: LeafNeighbours<'_>,
        ) -> crate::Result<(GeneralIntraLeafMode, ())> {
            self.visited.push(frontier.bru_active());
            self.gdf
                .read_for_block(work_unit, symbols, frontier, ByteOffset::new(0))?;
            self.ccso
                .read_for_block(work_unit, symbols, frontier, ByteOffset::new(0))?;
            Ok((GeneralIntraLeafMode::chroma(0), ()))
        }
    }

    let fixture = include_bytes!(
        "../../../../../../tests/conformance/vectors/valid/\
         syn-gdf-per-block-intra-128x128-q120.ivf"
    );
    let (sequence, mut core) = fixture_sequence_and_key_core(fixture);
    core.frame_is_intra = Some(false);
    let mut inter = splot_core::headers::frame::InterControl::default();
    (inter.use_bru, inter.bru_inactive) = (Some(true), Some(false));
    core.inter = Some(inter);
    let mut gdf = core.gdf_params.unwrap();
    (
        gdf.gdf_frame_enable,
        gdf.gdf_per_block,
        gdf.gdf_pic_qc_idx,
        gdf.gdf_pic_scale_idx,
    ) = (true, Some(true), Some(0), Some(0));
    core.gdf_params = Some(gdf);
    if let Some(lr) = core.lr_params.as_mut() {
        lr.uses_lr = false;
    }
    if let Some(tile) = core.tile_info.as_mut() {
        (tile.tile_cols, tile.tile_rows, tile.context_update_tile_id) = (1, 1, 0);
        tile.mi_col_starts = splot_core::tile::TileStarts::from_iter_checked([0, 32]).unwrap();
        tile.mi_row_starts = splot_core::tile::TileStarts::from_iter_checked([0, 32]).unwrap();
    }

    let mut enc_cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    );
    for (sel, val) in [
        (TileCdfSelector::BruMode, 0u8),
        (TileCdfSelector::UseGdf, 1),
        (TileCdfSelector::CcsoBlk { plane: 0, ctx: 0 }, 1),
        (TileCdfSelector::BruMode, 2),
        (
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 12,
            },
            0,
        ),
        (TileCdfSelector::UseGdf, 0),
        (TileCdfSelector::CcsoBlk { plane: 0, ctx: 2 }, 0),
        (TileCdfSelector::BruMode, 1),
        (TileCdfSelector::UseGdf, 1),
        (TileCdfSelector::CcsoBlk { plane: 0, ctx: 0 }, 1),
        (TileCdfSelector::BruMode, 2),
        (
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 12,
            },
            0,
        ),
        (TileCdfSelector::UseGdf, 1),
        (TileCdfSelector::CcsoBlk { plane: 0, ctx: 2 }, 1),
    ] {
        enc_cdfs
            .with_row_mut(sel, |row| encoder.write_symbol_u16(row, Symbol::new(val)))
            .unwrap()
            .unwrap();
    }
    let payload = encoder.finish().unwrap().into_bytes();

    let mut wu = make_test_work_unit_at(&payload, CdfUpdateMode::Enabled, 0..32, 0..32)
        .with_bru_tile_active(true);
    let init_cdf = wu
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(TileCdfSelector::UseGdf, |r| [r[0], r[1]])
        .unwrap();
    let gdf = GdfState::new(32, 32, &sequence, &core)
        .unwrap()
        .for_tile(0..32, 0..32, None)
        .unwrap();
    let ccso = CcsoState::active(
        4,
        [true, false, false],
        [false; super::super::CCSO_PLANES],
        (2, 2, 4),
        std::array::from_fn(|_| Vec::new()),
    )
    .unwrap();
    let mut cursor = GeneralIntraMultiblockCursor::new(
        &wu,
        &payload,
        &sequence,
        &core,
        crate::DecodeLimits::DEFAULT,
        TileTraversalStorage::default(),
    )
    .unwrap();
    let mut dec = SyncDecoder {
        gdf,
        ccso,
        visited: Vec::new(),
    };
    let mut on_pub = |_, ()| {};

    assert_eq!(
        cursor
            .decode_next_superblock(&mut wu, &mut dec, &mut on_pub)
            .unwrap(),
        Some([0, 0])
    );
    assert_ne!(
        wu.cdf_mut()
            .tile_cdfs_mut()
            .with_row_mut(TileCdfSelector::UseGdf, |r| [r[0], r[1]])
            .unwrap(),
        init_cdf
    );
    for expected in [Some([0, 16]), Some([16, 0]), Some([16, 16]), None] {
        assert_eq!(
            cursor
                .decode_next_superblock(&mut wu, &mut dec, &mut on_pub)
                .unwrap(),
            expected
        );
    }
    assert_eq!(dec.visited, [false, true, false, true]);
    assert_eq!(
        dec.gdf.into_grid().unwrap().unwrap(),
        crate::filters::gdf::GdfBlockGrid::new(64, 2, 2, vec![1, 0, 1, 1]).unwrap()
    );
    assert_eq!(
        [
            dec.ccso.block_value(0, 0, 0),
            dec.ccso.block_value(0, 0, 1),
            dec.ccso.block_value(0, 1, 0),
            dec.ccso.block_value(0, 1, 1)
        ],
        [1, 0, 1, 1]
    );
    let out = cursor.into_output();
    assert_eq!(out.symbols.symbol_count(), 14);
    out.symbols.exit_symbol().unwrap();
}
