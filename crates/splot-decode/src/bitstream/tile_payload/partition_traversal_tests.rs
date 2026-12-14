// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::ops::Range;

use super::super::TileCoeffFrameFacts;
use super::super::cdf::{
    FrameCdfSubset, TileCdfPolicyInput, TileCdfSelector as S, TileCdfWorkUnitBoundary,
    tile_cdf_save_policy,
};
use super::tree_walk::{TileTraversalStorage, leaf_fn};
use super::*;
use crate::bitstream::tile_payload::encode_symbol_sequence;
use crate::{DecodeLimitError, DecodeLimitThreshold};
use splot_core::segment::MAX_SEGMENTS;
use splot_core::span::{ByteOffset, ByteSpan};
use splot_core::symbol::{
    CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderCheckpoint, SymbolDecoderConfig,
};
use splot_core::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::tables::cdf::DEFAULT_Y_MODE_SET_CDF;

use PartitionTreeType as Tree;
use PartitionType as Part;
use TilePartitionLoopRestorationPlaneTool as LrTool;
use TilePartitionLoopRestorationState as LrState;

const BLOCK_4X4: usize = 0;
const BLOCK_4X8: usize = 1;
const BLOCK_8X4: usize = 2;
const BLOCK_8X8: usize = 3;
const BLOCK_16X8: usize = 5;
const BLOCK_32X32: usize = 9;
const BLOCK_64X32: usize = 11;
const BLOCK_64X64: usize = 12;
const BLOCK_128X64: usize = 14;
const BLOCK_128X128: usize = 15;
const BLOCK_32X8: usize = 22;
const PARTITION_CONTEXT_4X4_U8: u8 = 63;

const REGION_64X32: S = S::RegionType { ctx: 3 };
const REGION_32X32: S = S::RegionType { ctx: 2 };
const REGION_32X16: S = S::RegionType { ctx: 1 };
const RECT_32X16: S = S::RectType {
    plane_start: 0,
    ctx: 8,
};
const EXT_32X16: S = S::DoExtPartition {
    plane_start: 0,
    ctx: 8,
};
const SPLIT_16X8: S = S::DoSplit {
    plane_start: 0,
    ctx: 4,
};

fn bs(idx: usize) -> BlockSize {
    BlockSize::new(idx).unwrap()
}

fn sym_at(payload: &[u8], offset: ByteOffset, mode: CdfUpdateMode) -> SymbolDecoder<'_> {
    SymbolDecoder::with_base_and_config(
        payload,
        offset,
        SymbolDecoderConfig::new().with_cdf_update_mode(mode),
    )
    .unwrap()
}

fn context_of(size: usize, sb_size: usize) -> TileMiSizeState {
    let mut state = TileMiSizeState::new_for_tile(0..size, 0..size, bs(sb_size)).unwrap();
    state.visit_region(
        0..size,
        &(0..size),
        |line| line.fill(PARTITION_CONTEXT_4X4_U8),
        |_| {},
    );
    state
}

fn frame(sb_size: usize) -> TilePartitionFrameFacts {
    TilePartitionFrameFacts::new(
        64,
        64,
        sb_size,
        3,
        true,
        true,
        true,
        false,
        false,
        false,
        LrState::NoSyntax,
        PartitionFeatureFlags::new(true, true),
        4,
    )
    .unwrap()
}

fn frame_lr(tools: [LrTool; 3], on: [bool; 3], units: [usize; 3]) -> LrState {
    LrState::Frame(TilePartitionLoopRestorationFrameState::new(
        tools, on, units,
    ))
}

fn luma_lr(tool: LrTool, on: bool, unit: usize) -> LrState {
    frame_lr(
        [tool, LrTool::None, LrTool::None],
        [on, false, false],
        [unit, 0, 0],
    )
}

fn lr_row(wu: &mut DecodeTileWorkUnit, row: S) -> [u16; 3] {
    wu.cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(row, |c| [c[0], c[1], c[2]])
        .unwrap()
}

pub(crate) fn make_work_unit(payload: &[u8], update_mode: CdfUpdateMode) -> DecodeTileWorkUnit {
    make_work_unit_at(payload, update_mode, 0..64, 0..64)
}

pub(crate) fn make_work_unit_at(
    payload: &[u8],
    update_mode: CdfUpdateMode,
    mi_row_range: Range<u32>,
    mi_col_range: Range<u32>,
) -> DecodeTileWorkUnit {
    DecodeTileWorkUnit {
        tile_num: 0,
        mi_row_range,
        mi_col_range,
        payload_index: 0,
        tile_byte_span: ByteSpan::new(ByteOffset::new(128), payload.len() as u64),
        coeff_frame_facts: TileCoeffFrameFacts {
            enable_fsc: false,
            enable_intra_ist: false,
            enable_inter_ist: false,
            enable_chroma_dctonly: false,
            enable_cctx: false,
            reduced_tx_part_set: false,
            reduced_tx_set: 0,
            lossless_array: [false; MAX_SEGMENTS],
            allow_tcq: false,
            allow_parity_hiding: false,
            base_q_idx: 0,
        },
        cdf: TileCdfWorkUnitBoundary::new(
            update_mode,
            tile_cdf_save_policy(TileCdfPolicyInput::single_tile_default(), 0).unwrap(),
            std::sync::Arc::new(FrameCdfSubset::from_defaults()),
        ),
        bru_tile_active: None,
        #[cfg(feature = "block-evidence")]
        entropy_transform: None,
    }
}

#[derive(Clone, Copy)]
struct CapturedLeaf {
    frontier: DecodeBlockFrontier,
    symbol_count: u64,
    symbol_checkpoint: SymbolDecoderCheckpoint,
}

fn run_first_superblock<'payload>(
    payload: &'payload [u8],
    work_unit: &mut DecodeTileWorkUnit,
    frame: TilePartitionFrameFacts,
    limits: DecodeLimits,
) -> Result<(Vec<CapturedLeaf>, GeneralIntraPartitionTreeOutput<'payload>), GeneralIntraTreeWalkError>
{
    let rows = work_unit.mi_row_range().start as usize
        ..(work_unit.mi_row_range().end as usize).min(frame.mi_rows);
    let cols = work_unit.mi_col_range().start as usize
        ..(work_unit.mi_col_range().end as usize).min(frame.mi_cols);
    let mut mi_sizes = TileMiSizeState::new_for_tile(rows, cols, frame.sb_size()).unwrap();
    let mut cursor = GeneralIntraPartitionTreeCursor::new_with_bytes(
        work_unit,
        payload,
        frame,
        limits,
        TileTraversalStorage::default(),
    )?;
    let mut frontiers = Vec::new();
    cursor.decode_next_superblock_with_publication(
        work_unit,
        &mut mi_sizes,
        &mut leaf_fn(|_, symbols, frontier, _| {
            frontiers.push(CapturedLeaf {
                frontier: *frontier,
                symbol_count: symbols.symbol_count(),
                symbol_checkpoint: symbols.checkpoint(),
            });
            let leaf = if frontier.is_chroma_part() {
                GeneralIntraLeafMode::chroma(0)
            } else {
                GeneralIntraLeafMode::luma(
                    IntraJointMode::DC,
                    IntraYMode::Dc,
                    0,
                    0,
                    MrlSelection::Disabled,
                )
                .with_uv(0)
            };
            Ok((leaf, ()))
        }),
        &mut |_, ()| {},
    )?;
    Ok((frontiers, cursor.into_output()))
}

fn run_sb(
    payload: &[u8],
    mode: CdfUpdateMode,
    facts: TilePartitionFrameFacts,
) -> (Vec<CapturedLeaf>, GeneralIntraPartitionTreeOutput<'_>) {
    let mut wu = make_work_unit(payload, mode);
    run_first_superblock(payload, &mut wu, facts, DecodeLimits::DEFAULT).unwrap()
}

fn assert_step_limit(err: GeneralIntraTreeWalkError, actual: u64) {
    match err {
        GeneralIntraTreeWalkError::Traversal(TilePartitionTraversalError::Limit(
            DecodeLimitError::LimitExceeded { check },
        )) => {
            assert_eq!(
                (check.name(), check.actual()),
                (DecodeLimitName::MaxTilePartitionSteps, actual)
            );
        }
        other => panic!("expected partition step limit error, got {other:?}"),
    }
}

fn assert_cursor_unsupported(
    facts: TilePartitionFrameFacts,
    expected: TilePartitionTraversalUnsupported,
) {
    let payload = [0x00, 0x80];
    let wu = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let before = wu.cdf().tile_cdfs().clone();
    let err = GeneralIntraPartitionTreeCursor::new_with_bytes(
        &wu,
        &payload,
        facts,
        DecodeLimits::DEFAULT,
        TileTraversalStorage::default(),
    )
    .err()
    .unwrap();
    assert!(matches!(err, TilePartitionTraversalError::Unsupported(actual) if actual == expected));
    assert_eq!(wu.cdf().tile_cdfs(), &before);
}

fn root_call(b_size: usize) -> TilePartitionCall {
    TilePartitionCall::root(0, 0, bs(b_size), true)
}

fn extended_sdp_child(
    b_size: usize,
    parent: usize,
    tree: Tree,
    allowed: bool,
) -> TilePartitionCall {
    TilePartitionCall::child(
        0,
        0,
        bs(b_size),
        Some(bs(parent)),
        false,
        true,
        tree,
        allowed,
        false,
    )
}

fn walk_edge_superblock(
    enable_extended_sdp: bool,
    payload: &[u8],
) -> (Vec<CapturedLeaf>, GeneralIntraPartitionTreeOutput<'_>) {
    let mut facts = frame(BLOCK_64X64);
    (
        facts.mi_rows,
        facts.mi_cols,
        facts.frame_is_intra,
        facts.enable_extended_sdp,
    ) = (2, 8, false, enable_extended_sdp);
    run_sb(payload, CdfUpdateMode::Disabled, facts)
}

fn assert_walk_end(output: &mut GeneralIntraPartitionTreeOutput<'_>, walk_symbols: usize) {
    assert_eq!(output.symbols.symbol_count(), walk_symbols as u64);
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    assert_eq!(
        cdfs.with_row_mut(S::DeltaQ, |r| output.symbols.read_symbol_u16(r))
            .unwrap()
            .unwrap()
            .get(),
        2
    );
}

fn leaf_shape(leaf: &CapturedLeaf) -> (u64, usize, usize, bool) {
    (
        leaf.symbol_count,
        leaf.frontier.c,
        leaf.frontier.b_size.index(),
        leaf.frontier.intra_region,
    )
}

fn delta_q_terminated(symbols: &[(S, u8)]) -> Vec<u8> {
    let mut seq = symbols.to_vec();
    seq.push((S::DeltaQ, 2));
    encode_symbol_sequence(&seq)
}

fn walk_bru_superblock(
    bru_tile_active: bool,
    payload: &[u8],
) -> (Vec<CapturedLeaf>, GeneralIntraPartitionTreeOutput<'_>) {
    let mut wu = make_work_unit(payload, CdfUpdateMode::Disabled);
    wu.bru_tile_active = Some(bru_tile_active);
    let mut facts = frame(BLOCK_32X32);
    (facts.frame_is_intra, facts.enable_extended_sdp) = (false, true);
    run_first_superblock(payload, &mut wu, facts, DecodeLimits::DEFAULT).unwrap()
}

#[test]
fn walk_reads_intra_region_type_then_luma_tree_then_chroma_block() {
    let syms = [
        (REGION_64X32, INTRA_REGION),
        (RECT_32X16, 1),
        (EXT_32X16, 0),
        (SPLIT_16X8, 0),
        (SPLIT_16X8, 0),
    ];
    let payload = delta_q_terminated(&syms);
    let (leaves, mut out) = walk_edge_superblock(true, &payload);
    assert_eq!(
        leaves.iter().map(leaf_shape).collect::<Vec<_>>(),
        [
            (4, 0, BLOCK_16X8, true),
            (5, 4, BLOCK_16X8, true),
            (5, 0, BLOCK_64X32, true)
        ]
    );
    assert_eq!(
        (
            leaves[0].frontier.part,
            leaves[1].frontier.part,
            leaves[2].frontier.is_chroma_part()
        ),
        (DecodeBlockPart::LumaPart, DecodeBlockPart::LumaPart, true)
    );
    assert_walk_end(&mut out, syms.len());
}

#[test]
fn bru_inactive_superblock_reads_mode_then_infers_partition_none() {
    let payload = delta_q_terminated(&[(S::BruMode, 0)]);
    let (leaves, mut out) = walk_bru_superblock(true, &payload);
    assert_eq!(
        (
            leaves.len(),
            leaves[0].symbol_count,
            leaves[0].frontier.b_size.index(),
            leaves[0].frontier.bru_active()
        ),
        (1, 1, BLOCK_32X32, false)
    );
    assert_walk_end(&mut out, 1);
}

#[test]
fn bru_active_superblock_reads_its_partition() {
    let payload = delta_q_terminated(&[
        (S::BruMode, 2),
        (
            S::DoSplit {
                plane_start: 0,
                ctx: 8,
            },
            0,
        ),
    ]);
    let (leaves, mut out) = walk_bru_superblock(true, &payload);
    assert_eq!(
        (
            leaves.len(),
            leaves[0].symbol_count,
            leaves[0].frontier.bru_active()
        ),
        (1, 2, true)
    );
    assert_walk_end(&mut out, 2);
}

#[test]
fn inactive_bru_tile_reads_no_mode_symbol() {
    let payload = delta_q_terminated(&[]);
    let (leaves, mut out) = walk_bru_superblock(false, &payload);
    assert_eq!(
        (leaves[0].symbol_count, leaves[0].frontier.bru_active()),
        (0, false)
    );
    assert_walk_end(&mut out, 0);
}

#[test]
fn frame_level_lr_symbol_precedes_partition_read() {
    for (lr, row) in [
        (luma_lr(LrTool::WienerNs, true, 256), S::UseWienerNs),
        (luma_lr(LrTool::PcWiener, false, 256), S::UsePcWiener),
    ] {
        let payload = [0x00, 0x00, 0x80];
        let mut wu = make_work_unit(&payload, CdfUpdateMode::Enabled);
        let before = lr_row(&mut wu, row);
        let mut facts = frame(BLOCK_32X32);
        facts.loop_restoration = lr;
        let (frontiers, out) =
            run_first_superblock(&payload, &mut wu, facts, DecodeLimits::DEFAULT).unwrap();
        assert_eq!(
            (
                frontiers.len(),
                frontiers[0].symbol_count,
                frontiers[0].symbol_checkpoint
            ),
            (1, 2, out.symbols.checkpoint())
        );
        assert_ne!(lr_row(&mut wu, row), before);
    }
}

#[test]
fn switchable_luma_selection_controls_current_source_output() {
    let sel = |tool| S::FlexRestorationType { tool, plane: 0 };
    for (mut seq, exp_type, exp_syms, reads_second) in [
        (vec![(sel(0), 1)], LrUnitRestorationType::None, 1, false),
        (
            vec![(sel(0), 0), (sel(1), 1)],
            LrUnitRestorationType::PcWiener,
            2,
            true,
        ),
        (
            vec![(sel(0), 0), (sel(1), 0)],
            LrUnitRestorationType::WienerNonsep,
            2,
            true,
        ),
    ] {
        seq.push((
            S::DoSplit {
                plane_start: 0,
                ctx: 8,
            },
            0,
        ));
        let payload = encode_symbol_sequence(&seq);
        let mut wu = make_work_unit(&payload, CdfUpdateMode::Enabled);
        let (b0, b1) = (lr_row(&mut wu, sel(0)), lr_row(&mut wu, sel(1)));
        let mut facts = frame(BLOCK_32X32);
        facts.loop_restoration = luma_lr(LrTool::Switchable, true, 256);
        let (frontiers, out) =
            run_first_superblock(&payload, &mut wu, facts, DecodeLimits::DEFAULT).unwrap();
        assert_eq!(
            (frontiers[0].symbol_count, out.symbols.symbol_count()),
            (exp_syms + 1, exp_syms + 1)
        );
        assert_eq!(
            out.storage.active_source_blocks.is_empty(),
            !exp_type.is_active()
        );
        assert!(
            out.storage
                .active_source_blocks
                .iter()
                .all(|b| b.restoration_type == exp_type)
        );
        assert_eq!(
            (lr_row(&mut wu, sel(0)) != b0, lr_row(&mut wu, sel(1)) != b1),
            (true, reads_second)
        );
    }
}

#[test]
fn switchable_luma_without_frame_filter_reads_unit_wiener_filter() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut enc = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    );
    for tool in 0..2 {
        tile.with_row_mut(S::FlexRestorationType { tool, plane: 0 }, |r| {
            enc.write_symbol_u16(r, Symbol::new(0))
        })
        .unwrap()
        .unwrap();
    }
    enc.write_literal(1, 1).unwrap();
    let payload = enc.finish().unwrap().into_bytes();
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = luma_lr(LrTool::Switchable, false, 256);
    let (_, out) = run_sb(&payload, CdfUpdateMode::Disabled, facts);
    let f = &out.storage.unit_filters[0];
    assert_eq!(
        (
            out.symbols.symbol_count(),
            out.storage.unit_filters.len(),
            f.plane,
            f.unit_row,
            f.unit_col
        ),
        (4, 1, 0, 0, 0)
    );
    assert!(
        out.storage
            .active_source_blocks
            .iter()
            .all(|b| b.unit_filter_index == Some(0))
    );
}

#[test]
fn switchable_lr_rejects_chroma_before_symbol_read() {
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_lr(
        [LrTool::None, LrTool::Switchable, LrTool::None],
        [false, true, false],
        [0, 128, 0],
    );
    assert_cursor_unsupported(
        facts,
        TilePartitionTraversalUnsupported::ReadLoopRestoration,
    );
}

#[test]
fn inactive_frame_level_wiener_ns_advances_current_cursor_without_source_output() {
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = luma_lr(LrTool::WienerNs, true, 256);
    let (frontiers, out) = run_sb(&[0x00, 0x80], CdfUpdateMode::Enabled, facts);
    assert_eq!(
        (frontiers[0].symbol_count, out.symbols.symbol_count()),
        (2, 2)
    );
    assert!(
        out.symbols.consumed_bits().get() > 0
            && out.storage.active_source_blocks.is_empty()
            && out.storage.unit_filters.is_empty()
    );
}

#[test]
fn current_cursor_retains_active_frame_level_wiener_ns_source_blocks() {
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = luma_lr(LrTool::WienerNs, true, 256);
    let (_, out) = run_sb(&[0xFF, 0x00, 0x80], CdfUpdateMode::Enabled, facts);
    assert_eq!(out.storage.active_source_blocks.len(), 5);
    assert_eq!(
        out.storage.active_source_blocks[0],
        WienerNsLrSourceBlock {
            restoration_type: LrUnitRestorationType::WienerNonsep,
            plane: 0,
            unit_row: 0,
            unit_col: 0,
            unit_filter_index: None,
            tile_mi_row_start: 0,
            tile_mi_row_end: 64,
            tile_mi_col_end: 64,
            x: 0,
            y: 0,
            width: 256,
            height: 56,
            luma_start_x: 0,
            luma_end_x: 255,
            luma_start_y: 0,
            luma_end_y: 255,
            luma_stripe_start_y: 0,
            luma_stripe_end_y: 55,
        }
    );
}

#[test]
fn wiener_ns_unit_filter_reads_use_bank_for_merged_units_after_bank_growth() {
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut state = WienerNsUnitFilterState::default();
    let (zeros, ones) = ([0x00; 2048], [0xFF; 32]);
    for expected in 1..=2 {
        read_wiener_ns_unit_filter(
            1,
            &mut cdfs,
            &mut sym_at(&zeros, ByteOffset::new(0), CdfUpdateMode::Disabled),
            &mut state,
        )
        .unwrap();
        assert_eq!(state.bank_size[1], expected);
    }
    let mut sym = sym_at(&ones, ByteOffset::new(0), CdfUpdateMode::Disabled);
    let before = sym.symbol_count();
    read_wiener_ns_unit_filter(1, &mut cdfs, &mut sym, &mut state).unwrap();
    assert_eq!((sym.symbol_count() - before, state.bank_size[1]), (2, 2));
}

#[test]
fn active_lr_source_blocks_track_stripe_bounds() {
    let mut facts = frame(BLOCK_64X64);
    facts.loop_restoration = luma_lr(LrTool::WienerNs, true, 256);
    let (_, out) = run_sb(&[0xFF, 0x00, 0x80], CdfUpdateMode::Enabled, facts);
    assert_eq!(out.storage.active_source_blocks.len(), 5);
    let b = out
        .storage
        .active_source_blocks
        .iter()
        .find(|b| b.y == 56 && b.x == 0)
        .unwrap();
    assert_eq!(
        (b.y, b.luma_stripe_start_y, b.luma_stripe_end_y),
        (56, 56, 119)
    );
}

#[test]
fn active_lr_source_bounds_clamp_to_tile_when_loopfilters_across_tiles_disabled() {
    let payload = [0xFF, 0x00, 0x80];
    let mut wu = make_work_unit_at(&payload, CdfUpdateMode::Enabled, 0..32, 0..32);
    let mut facts = frame(BLOCK_32X32);
    facts.disable_loopfilters_across_tiles = true;
    facts.loop_restoration = luma_lr(LrTool::WienerNs, true, 256);
    let (_, out) = run_first_superblock(&payload, &mut wu, facts, DecodeLimits::DEFAULT).unwrap();
    let b = &out.storage.active_source_blocks[0];
    assert_eq!(
        (
            out.storage.active_source_blocks.len(),
            b.luma_end_x,
            b.luma_end_y
        ),
        (3, 127, 127)
    );
}

#[test]
fn current_cursor_honors_zero_step_limit_before_lr_symbol() {
    let payload = [0x00, 0x80];
    let mut wu = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let before = wu.cdf().tile_cdfs().clone();
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = luma_lr(LrTool::WienerNs, true, 256);
    let err = run_first_superblock(
        &payload,
        &mut wu,
        facts,
        DecodeLimits::unlimited().with_max_tile_partition_steps(DecodeLimitThreshold::Max(0)),
    )
    .err()
    .unwrap();
    assert_step_limit(err, 1);
    assert_eq!(wu.cdf().tile_cdfs(), &before);
}

#[test]
fn current_cursor_retains_sdp_chroma_lr_source_blocks() {
    let payload = encode_symbol_sequence(&[
        (
            S::DoSplit {
                plane_start: 0,
                ctx: 12,
            },
            0,
        ),
        (S::UseWienerNs, 1),
    ]);
    let mut facts = frame(BLOCK_64X64);
    facts.enable_sdp = true;
    facts.loop_restoration = frame_lr(
        [LrTool::None, LrTool::WienerNs, LrTool::None],
        [false, true, false],
        [0, 256, 0],
    );
    let (_, out) = run_sb(&payload, CdfUpdateMode::Enabled, facts);
    assert!(
        !out.storage.active_source_blocks.is_empty()
            && out
                .storage
                .active_source_blocks
                .iter()
                .all(|b| b.plane == 1)
    );
}

#[test]
fn current_cursor_advances_every_covered_inactive_wiener_ns_unit() {
    let mut facts = frame(BLOCK_128X128);
    facts.loop_restoration = luma_lr(LrTool::WienerNs, true, 64);
    let (frontiers, out) = run_sb(&[0x00; 12], CdfUpdateMode::Enabled, facts);
    assert_eq!(
        (frontiers[0].symbol_count, out.symbols.symbol_count()),
        (5, 5)
    );
    assert!(out.storage.active_source_blocks.is_empty());
}

#[test]
fn frame_level_wiener_ns_rejects_invalid_unit_size_before_partition_read() {
    let payload = [0x00, 0x80];
    let mut wu = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = luma_lr(LrTool::WienerNs, true, 0);
    let err = run_first_superblock(&payload, &mut wu, facts, DecodeLimits::DEFAULT)
        .err()
        .unwrap();
    assert!(matches!(
        err,
        GeneralIntraTreeWalkError::Traversal(
            TilePartitionTraversalError::InvalidLoopRestorationUnitSize {
                plane: 0,
                unit_size: 0
            }
        )
    ));
}

#[test]
fn geometry_sdp_bounds_and_child_order() {
    let r64 = root_call(BLOCK_64X64);
    let g = r64.chroma_ref(ChromaRefGeometry::new(4, 4, bs(BLOCK_32X32)));
    assert_eq!((g.row, g.col, g.size.index()), (0, 0, BLOCK_64X64));

    let ch = child_calls(
        r64,
        r64.own_chroma_ref(),
        Part::Horz,
        valid_subsize(Part::Horz, r64.b_size).unwrap(),
        &frame(BLOCK_64X64),
        true,
    )
    .unwrap();
    for (child, &inh) in ch.as_slice().iter().zip(ch.chroma_refs()) {
        let g = child.chroma_ref(inh);
        assert_eq!((g.row, g.col, g.size.index()), (0, 0, BLOCK_64X64));
    }

    let mixed_call = TilePartitionCall::child(
        30,
        184,
        bs(BLOCK_4X8),
        Some(bs(BLOCK_32X8)),
        true,
        false,
        Tree::Shared,
        true,
        false,
    );
    let cr_ref = ChromaRefGeometry::new(28, 184, bs(BLOCK_32X8));
    assert!(
        decode_block_frontier(
            mixed_call,
            mixed_call.chroma_ref(cr_ref),
            &frame(BLOCK_64X64),
            mixed_call.b_size,
            true,
            DecodeBlockPart::Shared
        )
        .shared_mixed_chroma_ref_forces_inter()
    );

    let (f, lr, cr) = (
        frame(BLOCK_64X64),
        r64.with_tree_type(Tree::LumaPart),
        r64.with_tree_type(Tree::ChromaPart),
    );
    for (cp, exp) in [(Part::Horz, true), (Part::Vert, false)] {
        let mut s = SdpPartitionState::default();
        assert!(s.record_partition(&f, lr, Part::Horz4A));
        assert_eq!(s.record_partition(&f, cr, cp), exp);
    }
    for part in [Part::None, Part::Horz] {
        let mut s = SdpPartitionState::default();
        assert!(s.record_partition(&f, lr, part));
        assert_eq!(s.forced_chroma_partition(&f, cr), Some(part));
    }
    let mut s = SdpPartitionState::default();
    s.record_partition(&f, lr, Part::Split);
    assert_eq!(s.forced_chroma_partition(&f, cr), None);
    let mut s = SdpPartitionState::default();
    s.record_partition(&f, lr, Part::None);
    assert_eq!(s.forced_chroma_partition(&f, lr), None);
    assert_eq!(
        s.forced_chroma_partition(
            &f,
            root_call(BLOCK_128X128).with_tree_type(Tree::ChromaPart)
        ),
        None
    );
    let mut inter = f;
    inter.frame_is_intra = false;
    assert_eq!(s.forced_chroma_partition(&inter, cr), None);

    let cr_nocfl = cr.with_cfl_allowed_in_sdp(false);
    let cr_ch = child_calls(
        cr_nocfl,
        cr_nocfl.own_chroma_ref(),
        Part::Vert,
        valid_subsize(Part::Vert, cr_nocfl.b_size).unwrap(),
        &f,
        false,
    )
    .unwrap();
    assert!(cr_ch.as_slice().iter().all(|c| !c.cfl_allowed_in_sdp()));

    for (part, b_size, exp) in [
        (Part::Horz, BLOCK_32X32, &[(0, 0), (4, 0)][..]),
        (Part::Vert, BLOCK_32X32, &[(0, 0), (0, 4)]),
        (
            Part::Split,
            BLOCK_128X128,
            &[(0, 0), (0, 16), (16, 0), (16, 16)],
        ),
        (Part::Horz3, BLOCK_32X32, &[(0, 0), (2, 0), (2, 4), (6, 0)]),
        (Part::Vert3, BLOCK_32X32, &[(0, 0), (0, 2), (4, 2), (0, 6)]),
        (Part::Horz4A, BLOCK_32X32, &[(0, 0), (1, 0), (3, 0), (7, 0)]),
        (Part::Horz4B, BLOCK_32X32, &[(0, 0), (1, 0), (5, 0), (7, 0)]),
        (Part::Vert4A, BLOCK_32X32, &[(0, 0), (0, 1), (0, 3), (0, 7)]),
        (Part::Vert4B, BLOCK_32X32, &[(0, 0), (0, 1), (0, 5), (0, 7)]),
    ] {
        let call = root_call(b_size);
        let sub = valid_subsize(part, call.b_size).unwrap();
        let pos: Vec<_> = child_calls(
            call,
            call.own_chroma_ref(),
            part,
            sub,
            &frame(b_size),
            false,
        )
        .unwrap()
        .as_slice()
        .iter()
        .map(|c| (c.r(), c.c()))
        .collect();
        assert_eq!(pos.as_slice(), exp);
    }

    let bounds = TilePartitionBounds {
        mi_row_start: 16,
        mi_row_end: 80,
        mi_col_start: 16,
        mi_col_end: 80,
    };
    for (r, c, u, l) in [
        (16, 16, false, false),
        (16, 20, false, true),
        (20, 16, true, false),
        (20, 20, true, true),
    ] {
        let call = TilePartitionCall::root(r, c, bs(BLOCK_32X32), true);
        assert_eq!((bounds.avail_u(call), bounds.avail_l(call)), (u, l));
    }

    let payload = [0xFF, 0xFF];
    let wu = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut edge_f = frame(BLOCK_32X32);
    edge_f.mi_cols = 4;
    let mut sym = sym_at(&payload, wu.tile_byte_span().start, CdfUpdateMode::Enabled);
    assert_eq!(
        (
            read_frontier_partition_decision(
                root_call(BLOCK_32X32),
                edge_f,
                TilePartitionBounds::from_work_unit(&wu),
                &context_of(64, BLOCK_64X64),
                None,
                &mut FrameCdfSubset::from_defaults().tile_copy(),
                &mut sym
            )
            .unwrap(),
            sym.symbol_count(),
        ),
        (Part::Vert, 0)
    );

    let p2 = [0xFF, 0x00, 0x80];
    let wu2 = make_work_unit_at(&p2, CdfUpdateMode::Enabled, 16..160, 16..160);
    let mut f256 = frame(BLOCK_128X128);
    (f256.mi_rows, f256.mi_cols) = (256, 256);
    assert_eq!(
        read_frontier_partition_decision(
            TilePartitionCall::root(16, 16, bs(BLOCK_128X128), true),
            f256,
            TilePartitionBounds::from_work_unit(&wu2),
            &context_of(256, BLOCK_128X128),
            None,
            &mut FrameCdfSubset::from_defaults().tile_copy(),
            &mut sym_at(&p2, wu2.tile_byte_span().start, CdfUpdateMode::Enabled)
        )
        .unwrap(),
        Part::Split
    );

    assert_eq!(
        (
            partition_cdf_plane(Tree::Shared),
            partition_cdf_plane(Tree::LumaPart),
            partition_cdf_plane(Tree::ChromaPart)
        ),
        (0, 0, 1)
    );
    assert!(matches!(
        checked_add("r", usize::MAX, 1).unwrap_err(),
        TilePartitionTraversalError::CoordinateOverflow {
            coordinate: "r",
            base: usize::MAX,
            offset: 1
        }
    ));
    assert!(matches!(
        checked_scaled_add("c", 0, usize::MAX, 2).unwrap_err(),
        TilePartitionTraversalError::CoordinateOffsetOverflow {
            coordinate: "c",
            left: usize::MAX,
            right: 2
        }
    ));
    assert!(matches!(
        valid_subsize(Part::Vert, bs(BLOCK_4X8)).unwrap_err(),
        TilePartitionTraversalError::InvalidPartitionSubsize {
            partition: Part::Vert,
            b_size: BLOCK_4X8
        }
    ));
}

#[test]
fn cursor_extended_sdp_bru_lr_gates_and_limits() {
    let (frontiers, mut output) = run_sb(&[0x00, 0x80], CdfUpdateMode::Enabled, frame(BLOCK_32X32));
    let c = &frontiers[0];
    assert_eq!(
        (
            frontiers.len(),
            c.frontier.r,
            c.frontier.c,
            c.frontier.b_size.index(),
            c.symbol_count,
            c.symbol_checkpoint.symbol_count
        ),
        (1, 0, 0, BLOCK_32X32, 1, 1)
    );
    assert_eq!(c.symbol_checkpoint, output.symbols.checkpoint());
    let mut row = DEFAULT_Y_MODE_SET_CDF;
    assert_eq!(
        (
            output.symbols.read_symbol_u16(&mut row).unwrap().get(),
            output.symbols.symbol_count()
        ),
        (0, 2)
    );

    let (f4, _) = run_sb(&[0x80], CdfUpdateMode::Enabled, frame(BLOCK_4X4));
    assert_eq!(
        (
            f4.len(),
            f4[0].frontier.b_size.index(),
            f4[0].frontier.chroma_offset,
            f4[0].frontier.has_chroma
        ),
        (1, BLOCK_4X4, true, true)
    );

    let r128 = root_call(BLOCK_128X128);
    let sub128 = valid_subsize(Part::Split, r128.b_size).unwrap();
    let mut f_sdp = frame(BLOCK_128X128);
    f_sdp.enable_sdp = true;
    let c0 = child_calls(
        r128,
        r128.own_chroma_ref(),
        Part::Split,
        sub128,
        &f_sdp,
        false,
    )
    .unwrap()
    .as_slice()[0];
    assert!(c0.b_size.index() == BLOCK_64X64 && is_intra_sdp_shared_root(&f_sdp, c0));

    let mut f_ext = frame(BLOCK_128X128);
    (f_ext.enable_extended_sdp, f_ext.frame_is_intra) = (true, false);
    let ce = child_calls(
        r128,
        r128.own_chroma_ref(),
        Part::Split,
        sub128,
        &f_ext,
        false,
    )
    .unwrap()
    .as_slice()[0];
    assert!(
        ce.b_size.index() == BLOCK_64X64
            && ce.extended_sdp_allowed()
            && should_read_extended_sdp_region_type(&f_ext, ce, Part::Horz, true)
    );

    let mut f_rsdp = frame(BLOCK_64X64);
    f_rsdp.enable_sdp = true;
    let (fl, ol) = run_sb(&[0x00, 0x80], CdfUpdateMode::Enabled, f_rsdp);
    assert_eq!(
        (
            fl[0].frontier.b_size.index(),
            fl[0].frontier.has_chroma,
            ol.symbols.symbol_count()
        ),
        (BLOCK_64X64, false, 1)
    );

    let mut f_iesdp = frame(BLOCK_32X32);
    f_iesdp.enable_extended_sdp = true;
    let (fi, oi) = run_sb(&[0x00, 0x80], CdfUpdateMode::Enabled, f_iesdp);
    assert_eq!(
        (fi[0].frontier.b_size.index(), oi.symbols.symbol_count()),
        (BLOCK_32X32, 1)
    );

    for (sb_size, mut call, part, bru, reg, exp) in [
        (
            BLOCK_32X32,
            root_call(BLOCK_32X32),
            Part::Horz,
            true,
            MIXED_REGION,
            0,
        ),
        (
            BLOCK_64X64,
            extended_sdp_child(BLOCK_32X32, BLOCK_64X64, Tree::Shared, true),
            Part::Horz,
            true,
            MIXED_REGION,
            1,
        ),
        (
            BLOCK_128X128,
            extended_sdp_child(BLOCK_32X32, BLOCK_128X128, Tree::Shared, true),
            Part::Vert,
            false,
            INTRA_REGION,
            0,
        ),
    ] {
        let p = encode_symbol_sequence(&[(S::RegionType { ctx: 2 }, reg)]);
        let mut sym = sym_at(&p, ByteOffset::new(0), CdfUpdateMode::Disabled);
        let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
        let mut facts = frame(sb_size);
        (facts.enable_extended_sdp, facts.frame_is_intra) = (true, false);
        let using =
            read_extended_sdp_region_type(&facts, &mut call, part, bru, &mut cdfs, &mut sym)
                .unwrap();
        assert_eq!(
            (
                using,
                call.tree_type(),
                call.intra_region(),
                sym.symbol_count()
            ),
            (false, Tree::Shared, false, exp)
        );
    }

    let child32 = extended_sdp_child(BLOCK_32X32, BLOCK_128X128, Tree::Shared, true);
    for (p, exp) in [
        (Part::Horz, true),
        (Part::Vert, true),
        (Part::Horz3, true),
        (Part::Vert3, true),
        (Part::None, false),
        (Part::Split, false),
        (Part::Horz4A, false),
        (Part::Horz4B, false),
        (Part::Vert4A, false),
        (Part::Vert4B, false),
    ] {
        assert_eq!(
            should_read_extended_sdp_region_type(&f_ext, child32, p, true),
            exp
        );
    }
    assert!(!should_read_extended_sdp_region_type(
        &f_ext,
        child32,
        Part::Horz,
        false
    ));
    assert!(!should_read_extended_sdp_region_type(
        &f_ext,
        r128,
        Part::Horz,
        true
    ));
    assert!(!should_read_extended_sdp_region_type(
        &f_ext,
        extended_sdp_child(BLOCK_32X32, BLOCK_128X128, Tree::LumaPart, true),
        Part::Horz,
        true
    ));
    assert!(!should_read_extended_sdp_region_type(
        &f_ext,
        extended_sdp_child(BLOCK_32X32, BLOCK_128X128, Tree::Shared, false),
        Part::Horz,
        true
    ));
    for (sz, exp) in [
        (BLOCK_8X8, true),
        (BLOCK_64X64, true),
        (BLOCK_8X4, false),
        (BLOCK_128X64, false),
    ] {
        assert_eq!(
            should_read_extended_sdp_region_type(
                &f_ext,
                extended_sdp_child(sz, BLOCK_128X128, Tree::Shared, true),
                Part::Vert,
                true
            ),
            exp
        );
    }
    let (mut intra_f, mut off_f) = (f_ext, f_ext);
    (intra_f.frame_is_intra, off_f.enable_extended_sdp) = (true, false);
    assert!(!should_read_extended_sdp_region_type(
        &intra_f,
        child32,
        Part::Horz,
        true
    ));
    assert!(!should_read_extended_sdp_region_type(
        &off_f,
        child32,
        Part::Horz,
        true
    ));

    let mixed_syms = [
        (REGION_64X32, MIXED_REGION),
        (REGION_32X32, MIXED_REGION),
        (RECT_32X16, 1),
        (EXT_32X16, 0),
        (REGION_32X16, MIXED_REGION),
        (REGION_32X16, MIXED_REGION),
        (SPLIT_16X8, 0),
        (REGION_32X16, MIXED_REGION),
        (SPLIT_16X8, 0),
    ];
    let p_mix = delta_q_terminated(&mixed_syms);
    let (lm, mut om) = walk_edge_superblock(true, &p_mix);
    assert_eq!(
        lm.iter().map(leaf_shape).collect::<Vec<_>>(),
        [(7, 0, BLOCK_16X8, false), (9, 4, BLOCK_16X8, false)]
    );
    assert!(
        lm.iter()
            .all(|l| l.frontier.part == DecodeBlockPart::Shared)
    );
    assert_walk_end(&mut om, mixed_syms.len());

    let no_ext_syms = [
        (RECT_32X16, 1),
        (EXT_32X16, 0),
        (SPLIT_16X8, 0),
        (SPLIT_16X8, 0),
    ];
    let p_no = delta_q_terminated(&no_ext_syms);
    let (ln, mut on) = walk_edge_superblock(false, &p_no);
    assert_eq!(
        ln.iter().map(leaf_shape).collect::<Vec<_>>(),
        [(3, 0, BLOCK_16X8, false), (4, 4, BLOCK_16X8, false)]
    );
    assert_walk_end(&mut on, no_ext_syms.len());

    let (le, oe) = walk_edge_superblock(true, &[]);
    assert!(le[0].symbol_count >= 1 && oe.symbols.exit_symbol().is_err());

    let p_sup = delta_q_terminated(&[(S::BruMode, 1)]);
    let (ls, mut os) = walk_bru_superblock(true, &p_sup);
    assert!(!ls[0].frontier.bru_active());
    assert_walk_end(&mut os, 1);
    let (_, ob) = walk_bru_superblock(true, &[]);
    assert!(ob.symbols.symbol_count() >= 1 && ob.symbols.exit_symbol().is_err());

    let mut f_unsup = frame(BLOCK_32X32);
    f_unsup.loop_restoration = LrState::UnsupportedReadLrSyntax;
    assert_cursor_unsupported(
        f_unsup,
        TilePartitionTraversalUnsupported::ReadLoopRestoration,
    );

    let payload = [0x00, 0x00, 0x80];
    let mut wu_bad = make_work_unit(&payload, CdfUpdateMode::Enabled);
    wu_bad
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(S::UseWienerNs, |r| r[1] = u16::MAX)
        .unwrap();
    let mut f_wn = frame(BLOCK_32X32);
    f_wn.loop_restoration = luma_lr(LrTool::WienerNs, true, 256);
    assert!(matches!(
        run_first_superblock(&payload, &mut wu_bad, f_wn, DecodeLimits::DEFAULT)
            .err()
            .unwrap(),
        GeneralIntraTreeWalkError::Traversal(TilePartitionTraversalError::LoopRestorationSymbol(
            splot_core::Error::InvalidSymbolCdf { .. }
        ))
    ));

    let mut f_pc = frame(BLOCK_32X32);
    f_pc.loop_restoration = luma_lr(LrTool::PcWiener, false, 256);
    let (_, out_pc) = run_sb(&[0xFF, 0x00, 0x80], CdfUpdateMode::Enabled, f_pc);
    assert_eq!(out_pc.storage.active_source_blocks.len(), 5);
    assert!(
        out_pc
            .storage
            .active_source_blocks
            .iter()
            .all(|b| b.restoration_type == LrUnitRestorationType::PcWiener)
    );

    let p_dis = [0x00, 0x80];
    let mut wu_dis = make_work_unit(&p_dis, CdfUpdateMode::Disabled);
    let before = wu_dis.cdf().tile_cdfs().clone();
    let (_, out_dis) = run_first_superblock(
        &p_dis,
        &mut wu_dis,
        frame(BLOCK_32X32),
        DecodeLimits::DEFAULT,
    )
    .unwrap();
    assert_eq!(
        (out_dis.symbols.symbol_count(), wu_dis.cdf().tile_cdfs()),
        (1, &before)
    );

    let wu_ok = make_work_unit(&p_dis, CdfUpdateMode::Enabled);
    for (ext, intra) in [(true, false), (false, false)] {
        let mut f_ok = frame(BLOCK_32X32);
        (f_ok.enable_extended_sdp, f_ok.frame_is_intra) = (ext, intra);
        assert!(
            GeneralIntraPartitionTreeCursor::new_with_bytes(
                &wu_ok,
                &p_dis,
                f_ok,
                DecodeLimits::DEFAULT,
                TileTraversalStorage::default()
            )
            .is_ok()
        );
    }

    let p_lim = [0xFF, 0x00, 0x80];
    let mut wu_l1 = make_work_unit(&p_lim, CdfUpdateMode::Enabled);
    assert_step_limit(
        run_first_superblock(
            &p_lim,
            &mut wu_l1,
            frame(BLOCK_32X32),
            DecodeLimits::unlimited().with_max_tile_partition_steps(DecodeLimitThreshold::Max(1)),
        )
        .err()
        .unwrap(),
        2,
    );
    let mut wu_l2 = make_work_unit(&p_lim, CdfUpdateMode::Enabled);
    let (flim, _) = run_first_superblock(
        &p_lim,
        &mut wu_l2,
        frame(BLOCK_32X32),
        DecodeLimits::unlimited()
            .with_max_tile_count(DecodeLimitThreshold::Max(1))
            .with_max_tile_partition_steps(DecodeLimitThreshold::Max(64)),
    )
    .unwrap();
    assert!(flim.len() > 1);
}
