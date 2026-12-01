// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::ops::Range;

use super::super::TileCoeffFrameFacts;
use super::super::cdf::{
    FrameCdfSubset, TileCdfPolicyInput, TileCdfSelector, TileCdfWorkUnitBoundary,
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

const BLOCK_4X4: usize = 0;
const BLOCK_4X8: usize = 1;
const BLOCK_32X32: usize = 9;
const BLOCK_64X64: usize = 12;
const BLOCK_128X128: usize = 15;
const BLOCK_32X8: usize = 22;
const BLOCK_8X4: usize = 2;
const BLOCK_8X8: usize = 3;
const BLOCK_16X8: usize = 5;
const BLOCK_64X32: usize = 11;
const BLOCK_128X64: usize = 14;
const PARTITION_CONTEXT_4X4_U8: u8 = 63;

/// MI-size lines of a `size`-square tile at the origin reading as 4x4 blocks.
fn context_of(size: usize, sb_size: usize) -> TileMiSizeState {
    let mut state =
        TileMiSizeState::new_for_tile(0..size, 0..size, BlockSize::new(sb_size).unwrap()).unwrap();
    state.visit_region(
        0..size,
        &(0..size),
        |line| line.fill(PARTITION_CONTEXT_4X4_U8),
        |_| {},
    );
    state
}

fn context() -> TileMiSizeState {
    context_of(64, BLOCK_64X64)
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
        TilePartitionLoopRestorationState::NoSyntax,
        PartitionFeatureFlags::new(true, true),
        4,
    )
    .unwrap()
}

fn frame_level_luma_lr(
    tool: TilePartitionLoopRestorationPlaneTool,
    frame_filters_on: bool,
    unit_size: usize,
) -> TilePartitionLoopRestorationState {
    TilePartitionLoopRestorationState::Frame(TilePartitionLoopRestorationFrameState::new(
        [
            tool,
            TilePartitionLoopRestorationPlaneTool::None,
            TilePartitionLoopRestorationPlaneTool::None,
        ],
        [frame_filters_on, false, false],
        [unit_size, 0, 0],
    ))
}

fn frame_level_wiener_ns(unit_size: usize) -> TilePartitionLoopRestorationState {
    frame_level_luma_lr(
        TilePartitionLoopRestorationPlaneTool::WienerNs,
        true,
        unit_size,
    )
}

fn frame_level_chroma_wiener_ns(unit_size: usize) -> TilePartitionLoopRestorationState {
    TilePartitionLoopRestorationState::Frame(TilePartitionLoopRestorationFrameState::new(
        [
            TilePartitionLoopRestorationPlaneTool::None,
            TilePartitionLoopRestorationPlaneTool::WienerNs,
            TilePartitionLoopRestorationPlaneTool::None,
        ],
        [false, true, false],
        [0, unit_size, 0],
    ))
}

fn frame_level_pc_wiener(unit_size: usize) -> TilePartitionLoopRestorationState {
    frame_level_luma_lr(
        TilePartitionLoopRestorationPlaneTool::PcWiener,
        false,
        unit_size,
    )
}

fn lr_unit_symbol_row(work_unit: &mut DecodeTileWorkUnit, row: TileCdfSelector) -> [u16; 3] {
    work_unit
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(row, |cdf| [cdf[0], cdf[1], cdf[2]])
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
        payload_range: 0..payload.len(),
        payload_index: 0,
        tile_byte_span: ByteSpan::new(ByteOffset::new(128), payload.len() as u64),
        tile_size: payload.len() as u64,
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
    let tile_rows = work_unit.mi_row_range().start as usize
        ..(work_unit.mi_row_range().end as usize).min(frame.mi_rows);
    let tile_cols = work_unit.mi_col_range().start as usize
        ..(work_unit.mi_col_range().end as usize).min(frame.mi_cols);
    let mut mi_sizes =
        TileMiSizeState::new_for_tile(tile_rows.clone(), tile_cols.clone(), frame.sb_size())
            .unwrap();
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

fn expect_tree_error<T>(result: Result<T, GeneralIntraTreeWalkError>) -> GeneralIntraTreeWalkError {
    assert!(result.is_err(), "expected partition tree error");
    result.err().unwrap()
}

fn assert_max_tile_partition_steps_limit(err: &TilePartitionTraversalError, actual: u64) {
    assert!(matches!(
        err,
        TilePartitionTraversalError::Limit(DecodeLimitError::LimitExceeded { .. })
    ));
    if let TilePartitionTraversalError::Limit(DecodeLimitError::LimitExceeded { check }) = err {
        assert_eq!(check.name(), DecodeLimitName::MaxTilePartitionSteps);
        assert_eq!(check.actual(), actual);
    }
}

fn assert_cursor_unsupported(
    frame: TilePartitionFrameFacts,
    expected: TilePartitionTraversalUnsupported,
) {
    let payload = [0x00, 0x80];
    let work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let err = GeneralIntraPartitionTreeCursor::new_with_bytes(
        &work_unit,
        &payload,
        frame,
        DecodeLimits::DEFAULT,
        TileTraversalStorage::default(),
    )
    .err()
    .unwrap();

    assert!(matches!(
        err,
        TilePartitionTraversalError::Unsupported(actual) if actual == expected
    ));
}

fn root_call(b_size: usize) -> TilePartitionCall {
    TilePartitionCall::root(0, 0, BlockSize::new(b_size).unwrap(), true)
}

fn assert_child_positions(partition: PartitionType, expected: &[(usize, usize)]) {
    assert_child_positions_for(partition, BLOCK_32X32, expected);
}

fn assert_child_positions_for(
    partition: PartitionType,
    b_size: usize,
    expected: &[(usize, usize)],
) {
    let positions = child_positions_for(partition, b_size);

    assert_eq!(positions.as_slice(), expected);
}

fn child_positions_for(partition: PartitionType, b_size: usize) -> Vec<(usize, usize)> {
    let call = root_call(b_size);
    let sub_size = valid_subsize(partition, call.b_size).unwrap();
    child_calls(
        call,
        call.own_chroma_ref(),
        partition,
        sub_size,
        &frame(b_size),
        false,
    )
    .unwrap()
    .as_slice()
    .iter()
    .map(|child| (child.r(), child.c()))
    .collect()
}

#[test]
fn chroma_ref_geometry_captures_own_block_until_chroma_offset() {
    let call = root_call(BLOCK_64X64);
    let other = ChromaRefGeometry::new(4, 4, BlockSize::new(BLOCK_32X32).unwrap());
    let geometry = call.chroma_ref(other);
    assert_eq!(
        (geometry.row, geometry.col, geometry.size.index()),
        (0, 0, BLOCK_64X64)
    );
}

#[test]
fn child_calls_thread_chroma_reference_to_chroma_offset_descendants() {
    let call = root_call(BLOCK_64X64);
    let sub_size = valid_subsize(PartitionType::Horz, call.b_size).unwrap();
    let children = child_calls(
        call,
        call.own_chroma_ref(),
        PartitionType::Horz,
        sub_size,
        &frame(BLOCK_64X64),
        true,
    )
    .unwrap();
    for (child, &inherited) in children.as_slice().iter().zip(children.chroma_refs()) {
        let geometry = child.chroma_ref(inherited);
        assert_eq!(
            (geometry.row, geometry.col, geometry.size.index()),
            (0, 0, BLOCK_64X64),
            "chroma-offset child must reference the parent §5.20.4.1 chroma geometry"
        );
    }
}

#[test]
fn shared_mixed_chroma_ref_size_mismatch_forces_inter() {
    let chroma_ref = ChromaRefGeometry::new(28, 184, BlockSize::new(BLOCK_32X8).unwrap());
    let call = TilePartitionCall::child(
        30,
        184,
        BlockSize::new(BLOCK_4X8).unwrap(),
        Some(BlockSize::new(BLOCK_32X8).unwrap()),
        true,
        false,
        PartitionTreeType::Shared,
        true,
        false,
    );

    let frontier = decode_block_frontier(
        call,
        call.chroma_ref(chroma_ref),
        &frame(BLOCK_64X64),
        call.b_size,
        true,
        DecodeBlockPart::Shared,
    );

    assert!(frontier.shared_mixed_chroma_ref_forces_inter());
}

#[test]
fn sdp_cfl_allowed_state_tracks_top_luma_and_chroma_partitions() {
    let frame = frame(BLOCK_64X64);
    let mut state = SdpPartitionState::default();
    let luma_root = root_call(BLOCK_64X64).with_tree_type(PartitionTreeType::LumaPart);
    let chroma_root = root_call(BLOCK_64X64).with_tree_type(PartitionTreeType::ChromaPart);

    assert!(state.record_partition(&frame, luma_root, PartitionType::Horz4A));
    assert!(state.record_partition(&frame, chroma_root, PartitionType::Horz));

    let mut state = SdpPartitionState::default();
    assert!(state.record_partition(&frame, luma_root, PartitionType::Horz4A));
    assert!(!state.record_partition(&frame, chroma_root, PartitionType::Vert));
}

#[test]
fn sdp_chroma_partition_forced_from_luma_when_chroma_follows_luma() {
    let frame = frame(BLOCK_64X64);
    let luma_root = root_call(BLOCK_64X64).with_tree_type(PartitionTreeType::LumaPart);
    let chroma_root = root_call(BLOCK_64X64).with_tree_type(PartitionTreeType::ChromaPart);

    for partition in [PartitionType::None, PartitionType::Horz] {
        let mut state = SdpPartitionState::default();
        assert!(state.record_partition(&frame, luma_root, partition));
        assert_eq!(
            state.forced_chroma_partition(&frame, chroma_root),
            Some(partition)
        );
    }
}

#[test]
fn sdp_chroma_partition_not_forced_when_trees_diverge_or_out_of_scope() {
    let frame = frame(BLOCK_64X64);
    let luma_root = root_call(BLOCK_64X64).with_tree_type(PartitionTreeType::LumaPart);
    let chroma_root = root_call(BLOCK_64X64).with_tree_type(PartitionTreeType::ChromaPart);

    let mut state = SdpPartitionState::default();
    state.record_partition(&frame, luma_root, PartitionType::Split);
    assert_eq!(state.forced_chroma_partition(&frame, chroma_root), None);

    let mut state = SdpPartitionState::default();
    state.record_partition(&frame, luma_root, PartitionType::None);
    assert_eq!(state.forced_chroma_partition(&frame, luma_root), None);

    let chroma_128 = root_call(BLOCK_128X128).with_tree_type(PartitionTreeType::ChromaPart);
    assert_eq!(state.forced_chroma_partition(&frame, chroma_128), None);

    let inter_frame = TilePartitionFrameFacts::new(
        64,
        64,
        BLOCK_64X64,
        3,
        true,
        true,
        false,
        false,
        false,
        false,
        TilePartitionLoopRestorationState::NoSyntax,
        PartitionFeatureFlags::new(true, true),
        4,
    )
    .unwrap();
    assert_eq!(
        state.forced_chroma_partition(&inter_frame, chroma_root),
        None
    );
}

#[test]
fn sdp_cfl_allowed_state_propagates_to_chroma_children() {
    let frame = frame(BLOCK_64X64);
    let chroma_root = root_call(BLOCK_64X64)
        .with_tree_type(PartitionTreeType::ChromaPart)
        .with_cfl_allowed_in_sdp(false);
    let sub_size = valid_subsize(PartitionType::Vert, chroma_root.b_size).unwrap();

    let children = child_calls(
        chroma_root,
        chroma_root.own_chroma_ref(),
        PartitionType::Vert,
        sub_size,
        &frame,
        false,
    )
    .unwrap();

    assert!(
        children
            .as_slice()
            .iter()
            .all(|child| !child.cfl_allowed_in_sdp())
    );
}

#[test]
fn current_cursor_reaches_root_frontier_with_live_symbol_checkpoint() {
    let payload = [0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);

    let (frontiers, mut output) = run_first_superblock(
        &payload,
        &mut work_unit,
        frame(BLOCK_32X32),
        DecodeLimits::DEFAULT,
    )
    .unwrap();
    assert_eq!(frontiers.len(), 1, "expected one flat-partition leaf");
    let captured = &frontiers[0];
    let frontier = &captured.frontier;

    assert_eq!(frontier.r, 0);
    assert_eq!(frontier.c, 0);
    assert_eq!(frontier.b_size.index(), BLOCK_32X32);
    assert_eq!(captured.symbol_count, 1);
    assert_eq!(captured.symbol_checkpoint.symbol_count, 1);
    assert_eq!(captured.symbol_checkpoint, output.symbols.checkpoint());
    let mut row = DEFAULT_Y_MODE_SET_CDF;
    assert_eq!(output.symbols.read_symbol_u16(&mut row).unwrap().get(), 0);
    assert_eq!(output.symbols.symbol_count(), 2);
}

#[test]
fn child_call_geometry_follows_spec_order_for_basic_partitions() {
    let cases: &[(PartitionType, &[(usize, usize)])] = &[
        (PartitionType::Horz, &[(0, 0), (4, 0)]),
        (PartitionType::Vert, &[(0, 0), (0, 4)]),
    ];

    for &(partition, expected) in cases {
        assert_child_positions(partition, expected);
    }
    assert_child_positions_for(
        PartitionType::Split,
        BLOCK_128X128,
        &[(0, 0), (0, 16), (16, 0), (16, 16)],
    );
}

#[test]
fn child_call_geometry_follows_spec_order_for_three_way_partitions() {
    let cases: &[(PartitionType, &[(usize, usize)])] = &[
        (PartitionType::Horz3, &[(0, 0), (2, 0), (2, 4), (6, 0)]),
        (PartitionType::Vert3, &[(0, 0), (0, 2), (4, 2), (0, 6)]),
    ];

    for &(partition, expected) in cases {
        assert_child_positions(partition, expected);
    }
}

#[test]
fn child_call_geometry_follows_spec_order_for_four_way_partitions() {
    let cases: &[(PartitionType, &[(usize, usize)])] = &[
        (PartitionType::Horz4A, &[(0, 0), (1, 0), (3, 0), (7, 0)]),
        (PartitionType::Horz4B, &[(0, 0), (1, 0), (5, 0), (7, 0)]),
        (PartitionType::Vert4A, &[(0, 0), (0, 1), (0, 3), (0, 7)]),
        (PartitionType::Vert4B, &[(0, 0), (0, 1), (0, 5), (0, 7)]),
    ];

    for &(partition, expected) in cases {
        assert_child_positions(partition, expected);
    }
}

#[test]
fn edge_implied_partition_consumes_no_symbol_before_first_child_frontier() {
    let payload = [0xFF, 0xFF];
    let work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_32X32);
    facts.mi_cols = 4;
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = SymbolDecoder::with_base_and_config(
        &payload,
        work_unit.tile_byte_span().start,
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    )
    .unwrap();

    let decision = read_frontier_partition_decision(
        root_call(BLOCK_32X32),
        facts,
        TilePartitionBounds::from_work_unit(&work_unit),
        &context(),
        None,
        &mut cdfs,
        &mut symbols,
    )
    .unwrap();

    assert_eq!(decision, PartitionType::Vert);
    assert_eq!(symbols.symbol_count(), 0);
}

#[test]
fn non_origin_tile_start_availability_uses_tile_bounds() {
    let bounds = TilePartitionBounds {
        mi_row_start: 16,
        mi_row_end: 80,
        mi_col_start: 16,
        mi_col_end: 80,
    };
    let start = TilePartitionCall::root(16, 16, BlockSize::new(BLOCK_32X32).unwrap(), true);
    let top_edge = TilePartitionCall::root(16, 20, BlockSize::new(BLOCK_32X32).unwrap(), true);
    let left_edge = TilePartitionCall::root(20, 16, BlockSize::new(BLOCK_32X32).unwrap(), true);
    let interior = TilePartitionCall::root(20, 20, BlockSize::new(BLOCK_32X32).unwrap(), true);

    assert!(!bounds.avail_u(start));
    assert!(!bounds.avail_l(start));
    assert!(!bounds.avail_u(top_edge));
    assert!(bounds.avail_l(top_edge));
    assert!(bounds.avail_u(left_edge));
    assert!(!bounds.avail_l(left_edge));
    assert!(bounds.avail_u(interior));
    assert!(bounds.avail_l(interior));
}

#[test]
fn non_origin_tile_square_split_does_not_read_neighbors_outside_tile() {
    let sparse_context = context_of(256, BLOCK_128X128);
    let payload = [0xFF, 0x00, 0x80];
    let work_unit = make_work_unit_at(&payload, CdfUpdateMode::Enabled, 16..160, 16..160);
    let mut facts = frame(BLOCK_128X128);
    facts.mi_rows = 256;
    facts.mi_cols = 256;
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let config = SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled);
    let mut symbols =
        SymbolDecoder::with_base_and_config(&payload, work_unit.tile_byte_span().start, config)
            .unwrap();

    let decision = read_frontier_partition_decision(
        TilePartitionCall::root(16, 16, BlockSize::new(BLOCK_128X128).unwrap(), true),
        facts,
        TilePartitionBounds::from_work_unit(&work_unit),
        &sparse_context,
        None,
        &mut cdfs,
        &mut symbols,
    )
    .unwrap();

    assert_eq!(decision, PartitionType::Split);
}

#[test]
fn chroma_offset_update_preserves_decode_block_has_chroma() {
    let payload = [0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);

    let (frontiers, _) = run_first_superblock(
        &payload,
        &mut work_unit,
        frame(BLOCK_4X4),
        DecodeLimits::DEFAULT,
    )
    .unwrap();
    assert_eq!(frontiers.len(), 1, "expected one 4x4 leaf");
    let frontier = &frontiers[0].frontier;

    assert_eq!(frontier.b_size.index(), BLOCK_4X4);
    assert!(frontier.chroma_offset);
    assert!(frontier.has_chroma);
}

#[test]
fn split_child_sdp_recognizes_nested_64x64_shared_roots() {
    let root = root_call(BLOCK_128X128);
    let sub_size = valid_subsize(PartitionType::Split, root.b_size).unwrap();
    let children = child_calls(
        root,
        root.own_chroma_ref(),
        PartitionType::Split,
        sub_size,
        &frame(BLOCK_128X128),
        false,
    )
    .unwrap();
    let mut facts = frame(BLOCK_128X128);
    facts.enable_sdp = true;

    let child = children.as_slice()[0];

    assert_eq!(child.b_size.index(), BLOCK_64X64);
    assert!(is_intra_sdp_shared_root(&facts, child));
}

#[test]
fn extended_sdp_propagates_through_large_parent_to_eligible_child() {
    let root = root_call(BLOCK_128X128);
    let sub_size = valid_subsize(PartitionType::Split, root.b_size).unwrap();
    let mut facts = frame(BLOCK_128X128);
    facts.enable_extended_sdp = true;
    facts.frame_is_intra = false;
    let children = child_calls(
        root,
        root.own_chroma_ref(),
        PartitionType::Split,
        sub_size,
        &facts,
        false,
    )
    .unwrap();
    let child = children.as_slice()[0];

    assert_eq!(child.b_size.index(), BLOCK_64X64);
    assert!(child.extended_sdp_allowed());
    assert!(should_read_extended_sdp_region_type(
        &facts,
        child,
        PartitionType::Horz,
        true
    ));
}

#[test]
fn root_sdp_luma_partition_none_reaches_frontier() {
    let payload = [0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_64X64);
    facts.enable_sdp = true;

    let (frontiers, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(frontiers[0].frontier.b_size.index(), BLOCK_64X64);
    assert!(!frontiers[0].frontier.has_chroma);
    assert_eq!(output.symbols.symbol_count(), 1);
}

#[test]
fn intra_extended_sdp_sequence_flag_is_inactive_for_traversal() {
    let payload = [0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_32X32);
    facts.enable_extended_sdp = true;

    let (frontiers, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(frontiers[0].frontier.b_size.index(), BLOCK_32X32);
    assert_eq!(output.symbols.symbol_count(), 1);
}

#[test]
fn inter_extended_sdp_root_does_not_consume_region_type() {
    let payload = encode_symbol_sequence(&[(TileCdfSelector::RegionType { ctx: 2 }, MIXED_REGION)]);
    let mut symbols = SymbolDecoder::with_base_and_config(
        &payload,
        ByteOffset::new(0),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut facts = frame(BLOCK_32X32);
    facts.enable_extended_sdp = true;
    facts.frame_is_intra = false;

    let mut call = root_call(BLOCK_32X32);
    let using_extended_sdp = read_extended_sdp_region_type(
        &facts,
        &mut call,
        PartitionType::Horz,
        true,
        &mut cdfs,
        &mut symbols,
    )
    .unwrap();

    assert!(!using_extended_sdp);
    assert_eq!(call.tree_type(), PartitionTreeType::Shared);
    assert!(!call.intra_region());
    assert_eq!(symbols.symbol_count(), 0);
}

#[test]
fn inter_extended_sdp_mixed_child_consumes_region_type() {
    let payload = encode_symbol_sequence(&[(TileCdfSelector::RegionType { ctx: 2 }, MIXED_REGION)]);
    let mut symbols = SymbolDecoder::with_base_and_config(
        &payload,
        ByteOffset::new(0),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut facts = frame(BLOCK_64X64);
    facts.enable_extended_sdp = true;
    facts.frame_is_intra = false;
    let mut call = TilePartitionCall::child(
        0,
        0,
        BlockSize::new(BLOCK_32X32).unwrap(),
        Some(BlockSize::new(BLOCK_64X64).unwrap()),
        false,
        true,
        PartitionTreeType::Shared,
        true,
        false,
    );

    let using_extended_sdp = read_extended_sdp_region_type(
        &facts,
        &mut call,
        PartitionType::Horz,
        true,
        &mut cdfs,
        &mut symbols,
    )
    .unwrap();

    assert!(!using_extended_sdp);
    assert_eq!(call.tree_type(), PartitionTreeType::Shared);
    assert!(!call.intra_region());
    assert_eq!(symbols.symbol_count(), 1);
}

fn extended_sdp_child(
    b_size: usize,
    tree_type: PartitionTreeType,
    allowed: bool,
) -> TilePartitionCall {
    TilePartitionCall::child(
        0,
        0,
        BlockSize::new(b_size).unwrap(),
        Some(BlockSize::new(BLOCK_128X128).unwrap()),
        false,
        true,
        tree_type,
        allowed,
        false,
    )
}

#[test]
fn extended_sdp_region_type_gate_requires_every_spec_term() {
    let mut facts = frame(BLOCK_128X128);
    facts.enable_extended_sdp = true;
    facts.frame_is_intra = false;
    let gate = |facts: &TilePartitionFrameFacts, call, partition, bru_active| {
        should_read_extended_sdp_region_type(facts, call, partition, bru_active)
    };
    let child = extended_sdp_child(BLOCK_32X32, PartitionTreeType::Shared, true);
    for partition in [
        PartitionType::Horz,
        PartitionType::Vert,
        PartitionType::Horz3,
        PartitionType::Vert3,
    ] {
        assert!(gate(&facts, child, partition, true), "{partition:?}");
    }
    for partition in [
        PartitionType::None,
        PartitionType::Split,
        PartitionType::Horz4A,
        PartitionType::Horz4B,
        PartitionType::Vert4A,
        PartitionType::Vert4B,
    ] {
        assert!(!gate(&facts, child, partition, true), "{partition:?}");
    }
    assert!(!gate(&facts, child, PartitionType::Horz, false));
    assert!(!gate(
        &facts,
        root_call(BLOCK_128X128),
        PartitionType::Horz,
        true
    ));
    let luma = extended_sdp_child(BLOCK_32X32, PartitionTreeType::LumaPart, true);
    assert!(!gate(&facts, luma, PartitionType::Horz, true));
    let disallowed = extended_sdp_child(BLOCK_32X32, PartitionTreeType::Shared, false);
    assert!(!gate(&facts, disallowed, PartitionType::Horz, true));
    for (b_size, expected) in [
        (BLOCK_8X8, true),
        (BLOCK_64X64, true),
        (BLOCK_8X4, false),
        (BLOCK_128X64, false),
    ] {
        let call = extended_sdp_child(b_size, PartitionTreeType::Shared, true);
        assert_eq!(
            gate(&facts, call, PartitionType::Vert, true),
            expected,
            "{b_size}"
        );
    }
    let mut intra = facts;
    intra.frame_is_intra = true;
    assert!(!gate(&intra, child, PartitionType::Horz, true));
    let mut off = facts;
    off.enable_extended_sdp = false;
    assert!(!gate(&off, child, PartitionType::Horz, true));
}

#[test]
fn inactive_bru_superblock_reads_no_region_type() {
    let payload = encode_symbol_sequence(&[(TileCdfSelector::RegionType { ctx: 2 }, INTRA_REGION)]);
    let mut symbols = SymbolDecoder::with_base_and_config(
        &payload,
        ByteOffset::new(0),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut facts = frame(BLOCK_128X128);
    facts.enable_extended_sdp = true;
    facts.frame_is_intra = false;
    let mut call = extended_sdp_child(BLOCK_32X32, PartitionTreeType::Shared, true);

    let using_extended_sdp = read_extended_sdp_region_type(
        &facts,
        &mut call,
        PartitionType::Vert,
        false,
        &mut cdfs,
        &mut symbols,
    )
    .unwrap();

    assert!(!using_extended_sdp);
    assert_eq!(call.tree_type(), PartitionTreeType::Shared);
    assert_eq!(symbols.symbol_count(), 0);
}

const REGION_64X32: TileCdfSelector = TileCdfSelector::RegionType { ctx: 3 };
const REGION_32X32: TileCdfSelector = TileCdfSelector::RegionType { ctx: 2 };
const REGION_32X16: TileCdfSelector = TileCdfSelector::RegionType { ctx: 1 };
const RECT_32X16: TileCdfSelector = TileCdfSelector::RectType {
    plane_start: 0,
    ctx: 8,
};
const EXT_32X16: TileCdfSelector = TileCdfSelector::DoExtPartition {
    plane_start: 0,
    ctx: 8,
};
const SPLIT_16X8: TileCdfSelector = TileCdfSelector::DoSplit {
    plane_start: 0,
    ctx: 4,
};

/// Walks the one superblock of a 2x8-MI inter frame. The 64x64 root takes the
/// implied `PARTITION_HORZ` and its 64x32 child the implied `PARTITION_VERT`,
/// so the first coded symbol is that child's `region_type`.
fn walk_edge_superblock(
    enable_extended_sdp: bool,
    payload: &[u8],
) -> (Vec<CapturedLeaf>, GeneralIntraPartitionTreeOutput<'_>) {
    let mut work_unit = make_work_unit(payload, CdfUpdateMode::Disabled);
    let mut facts = frame(BLOCK_64X64);
    facts.mi_rows = 2;
    facts.mi_cols = 8;
    facts.frame_is_intra = false;
    facts.enable_extended_sdp = enable_extended_sdp;
    run_first_superblock(payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap()
}

fn assert_walk_end(output: &mut GeneralIntraPartitionTreeOutput<'_>, walk_symbols: usize) {
    assert_eq!(output.symbols.symbol_count(), walk_symbols as u64);
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let marker = cdfs
        .with_row_mut(TileCdfSelector::DeltaQ, |row| {
            output.symbols.read_symbol_u16(row)
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        marker.get(),
        2,
        "the walk must stop right before the marker"
    );
}

fn leaf_shape(leaf: &CapturedLeaf) -> (u64, usize, usize, bool) {
    let frontier = &leaf.frontier;
    (
        leaf.symbol_count,
        frontier.c,
        frontier.b_size.index(),
        frontier.intra_region,
    )
}

#[test]
fn walk_reads_mixed_region_type_between_partition_and_children() {
    let symbols = [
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
    let payload = delta_q_terminated(&symbols);
    let (leaves, mut output) = walk_edge_superblock(true, &payload);

    let shapes: Vec<_> = leaves.iter().map(leaf_shape).collect();
    assert_eq!(
        shapes,
        [(7, 0, BLOCK_16X8, false), (9, 4, BLOCK_16X8, false)]
    );
    assert!(
        leaves
            .iter()
            .all(|leaf| leaf.frontier.part == DecodeBlockPart::Shared)
    );
    assert_walk_end(&mut output, symbols.len());
}

#[test]
fn walk_reads_intra_region_type_then_luma_tree_then_chroma_block() {
    let symbols = [
        (REGION_64X32, INTRA_REGION),
        (RECT_32X16, 1),
        (EXT_32X16, 0),
        (SPLIT_16X8, 0),
        (SPLIT_16X8, 0),
    ];
    let payload = delta_q_terminated(&symbols);
    let (leaves, mut output) = walk_edge_superblock(true, &payload);

    let shapes: Vec<_> = leaves.iter().map(leaf_shape).collect();
    assert_eq!(
        shapes,
        [
            (4, 0, BLOCK_16X8, true),
            (5, 4, BLOCK_16X8, true),
            (5, 0, BLOCK_64X32, true)
        ]
    );
    assert_eq!(leaves[0].frontier.part, DecodeBlockPart::LumaPart);
    assert_eq!(leaves[1].frontier.part, DecodeBlockPart::LumaPart);
    assert!(leaves[2].frontier.is_chroma_part());
    assert_walk_end(&mut output, symbols.len());
}

#[test]
fn walk_without_extended_sdp_reads_no_region_type() {
    let symbols = [
        (RECT_32X16, 1),
        (EXT_32X16, 0),
        (SPLIT_16X8, 0),
        (SPLIT_16X8, 0),
    ];
    let payload = delta_q_terminated(&symbols);
    let (leaves, mut output) = walk_edge_superblock(false, &payload);

    let shapes: Vec<_> = leaves.iter().map(leaf_shape).collect();
    assert_eq!(
        shapes,
        [(3, 0, BLOCK_16X8, false), (4, 4, BLOCK_16X8, false)]
    );
    assert_walk_end(&mut output, symbols.len());
}

#[test]
fn walk_region_type_past_tile_end_fails_the_symbol_exit_check() {
    let (leaves, output) = walk_edge_superblock(true, &[]);

    assert!(leaves[0].symbol_count >= 1);
    assert!(output.symbols.exit_symbol().is_err());
}

/// `symbols` then a `DeltaQ = 2` marker, entropy coded.
fn delta_q_terminated(symbols: &[(TileCdfSelector, u8)]) -> Vec<u8> {
    let mut sequence = symbols.to_vec();
    sequence.push((TileCdfSelector::DeltaQ, 2));
    encode_symbol_sequence(&sequence)
}

/// Walks the first 32x32 superblock of an inter frame whose tile carries
/// `bru_tile_active`, over `payload`.
fn walk_bru_superblock(
    bru_tile_active: bool,
    payload: &[u8],
) -> (Vec<CapturedLeaf>, GeneralIntraPartitionTreeOutput<'_>) {
    let mut work_unit = make_work_unit(payload, CdfUpdateMode::Disabled);
    work_unit.bru_tile_active = Some(bru_tile_active);
    let mut facts = frame(BLOCK_32X32);
    facts.frame_is_intra = false;
    facts.enable_extended_sdp = true;
    run_first_superblock(payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap()
}

#[test]
fn bru_inactive_superblock_reads_mode_then_infers_partition_none() {
    let payload = delta_q_terminated(&[(TileCdfSelector::BruMode, 0)]);
    let (leaves, mut output) = walk_bru_superblock(true, &payload);

    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].symbol_count, 1);
    assert_eq!(leaves[0].frontier.b_size.index(), BLOCK_32X32);
    assert!(!leaves[0].frontier.bru_active());
    assert_walk_end(&mut output, 1);
}

#[test]
fn bru_support_superblock_is_not_active() {
    let payload = delta_q_terminated(&[(TileCdfSelector::BruMode, 1)]);
    let (leaves, mut output) = walk_bru_superblock(true, &payload);

    assert!(!leaves[0].frontier.bru_active());
    assert_walk_end(&mut output, 1);
}

#[test]
fn bru_active_superblock_reads_its_partition() {
    let symbols = [
        (TileCdfSelector::BruMode, 2),
        (
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 8,
            },
            0,
        ),
    ];
    let payload = delta_q_terminated(&symbols);
    let (leaves, mut output) = walk_bru_superblock(true, &payload);

    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].symbol_count, 2);
    assert!(leaves[0].frontier.bru_active());
    assert_walk_end(&mut output, 2);
}

#[test]
fn inactive_bru_tile_reads_no_mode_symbol() {
    let payload = delta_q_terminated(&[]);
    let (leaves, mut output) = walk_bru_superblock(false, &payload);

    assert_eq!(leaves[0].symbol_count, 0);
    assert!(!leaves[0].frontier.bru_active());
    assert_walk_end(&mut output, 0);
}

#[test]
fn bru_mode_past_tile_end_fails_the_symbol_exit_check() {
    let payload: [u8; 0] = [];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Disabled);
    work_unit.bru_tile_active = Some(true);
    let mut facts = frame(BLOCK_32X32);
    facts.frame_is_intra = false;
    let (_, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert!(output.symbols.symbol_count() >= 1);
    assert!(output.symbols.exit_symbol().is_err());
}

#[test]
fn read_lr_gate_precedes_partition_symbol_reads() {
    let payload: [u8; 0] = [];
    let work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let before = work_unit.cdf().tile_cdfs().clone();
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = TilePartitionLoopRestorationState::UnsupportedReadLrSyntax;

    let err = GeneralIntraPartitionTreeCursor::new_with_bytes(
        &work_unit,
        &payload,
        facts,
        DecodeLimits::DEFAULT,
        TileTraversalStorage::default(),
    )
    .err()
    .unwrap();

    assert!(matches!(
        err,
        TilePartitionTraversalError::Unsupported(
            TilePartitionTraversalUnsupported::ReadLoopRestoration
        )
    ));
    assert_eq!(work_unit.cdf().tile_cdfs(), &before);
}

fn assert_frame_level_lr_symbol_precedes_partition_read(
    loop_restoration: TilePartitionLoopRestorationState,
    row: TileCdfSelector,
    cdf_update_message: &'static str,
) {
    let payload = [0x00, 0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let before = lr_unit_symbol_row(&mut work_unit, row);
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = loop_restoration;

    let (frontiers, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();
    assert_eq!(frontiers.len(), 1, "expected one leaf");
    let captured = &frontiers[0];

    assert_eq!(captured.symbol_count, 2);
    assert_eq!(captured.symbol_checkpoint.symbol_count, 2);
    assert_eq!(captured.symbol_checkpoint, output.symbols.checkpoint());
    assert_ne!(
        lr_unit_symbol_row(&mut work_unit, row),
        before,
        "{cdf_update_message}"
    );
}

#[test]
fn frame_level_lr_symbol_precedes_partition_read() {
    let cases = [
        (
            frame_level_wiener_ns(256),
            TileCdfSelector::UseWienerNs,
            "successful LR unit reads commit the tile-local UseWienerNs CDF row",
        ),
        (
            frame_level_pc_wiener(256),
            TileCdfSelector::UsePcWiener,
            "successful LR unit reads commit the tile-local UsePcWiener CDF row",
        ),
    ];
    for (loop_restoration, row, message) in cases {
        assert_frame_level_lr_symbol_precedes_partition_read(loop_restoration, row, message);
    }
}

#[test]
fn frame_level_lr_invalid_cdf_preserves_syntax_origin() {
    let payload = [0x00, 0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    work_unit
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(TileCdfSelector::UseWienerNs, |row| row[1] = u16::MAX)
        .unwrap();
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_level_wiener_ns(256);

    let error = expect_tree_error(run_first_superblock(
        &payload,
        &mut work_unit,
        facts,
        DecodeLimits::DEFAULT,
    ));
    assert!(matches!(
        error,
        GeneralIntraTreeWalkError::Traversal(TilePartitionTraversalError::LoopRestorationSymbol(
            splot_core::Error::InvalidSymbolCdf { .. }
        ))
    ));
}

#[test]
fn switchable_luma_selection_controls_current_source_output() {
    let selector = |tool| TileCdfSelector::FlexRestorationType { tool, plane: 0 };
    let cases = [
        (
            vec![(selector(0), 1)],
            LrUnitRestorationType::None,
            1,
            false,
        ),
        (
            vec![(selector(0), 0), (selector(1), 1)],
            LrUnitRestorationType::PcWiener,
            2,
            true,
        ),
        (
            vec![(selector(0), 0), (selector(1), 0)],
            LrUnitRestorationType::WienerNonsep,
            2,
            true,
        ),
    ];

    for (mut sequence, expected_type, expected_symbols, reads_second_selector) in cases {
        sequence.push((
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 8,
            },
            0,
        ));
        let payload = encode_symbol_sequence(&sequence);
        let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
        let first_before = lr_unit_symbol_row(
            &mut work_unit,
            TileCdfSelector::FlexRestorationType { tool: 0, plane: 0 },
        );
        let second_before = lr_unit_symbol_row(
            &mut work_unit,
            TileCdfSelector::FlexRestorationType { tool: 1, plane: 0 },
        );
        let mut facts = frame(BLOCK_32X32);
        facts.loop_restoration =
            frame_level_luma_lr(TilePartitionLoopRestorationPlaneTool::Switchable, true, 256);

        let (frontiers, output) =
            run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

        assert_eq!(frontiers[0].symbol_count, expected_symbols + 1);
        assert_eq!(output.symbols.symbol_count(), expected_symbols + 1);
        assert_eq!(
            output.storage.active_source_blocks.is_empty(),
            !expected_type.is_active()
        );
        assert!(
            output
                .storage
                .active_source_blocks
                .iter()
                .all(|block| block.restoration_type == expected_type)
        );
        assert_ne!(
            lr_unit_symbol_row(
                &mut work_unit,
                TileCdfSelector::FlexRestorationType { tool: 0, plane: 0 }
            ),
            first_before
        );
        assert_eq!(
            lr_unit_symbol_row(
                &mut work_unit,
                TileCdfSelector::FlexRestorationType { tool: 1, plane: 0 }
            ) != second_before,
            reads_second_selector
        );
    }
}

#[test]
fn switchable_luma_without_frame_filter_reads_unit_wiener_filter() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    );
    for tool in 0..2 {
        tile.with_row_mut(
            TileCdfSelector::FlexRestorationType { tool, plane: 0 },
            |row| encoder.write_symbol_u16(row, Symbol::new(0)),
        )
        .unwrap()
        .unwrap();
    }
    encoder.write_literal(1, 1).unwrap();
    let payload = encoder.finish().unwrap().into_bytes();
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Disabled);
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_level_luma_lr(
        TilePartitionLoopRestorationPlaneTool::Switchable,
        false,
        256,
    );

    let (_, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(output.symbols.symbol_count(), 4);
    assert_eq!(output.storage.unit_filters.len(), 1);
    assert_eq!(output.storage.unit_filters[0].plane, 0);
    assert_eq!(output.storage.unit_filters[0].unit_row, 0);
    assert_eq!(output.storage.unit_filters[0].unit_col, 0);
    assert!(
        output
            .storage
            .active_source_blocks
            .iter()
            .all(|block| block.unit_filter_index == Some(0))
    );
}

#[test]
fn switchable_lr_rejects_chroma_before_symbol_read() {
    let invalid_state = TilePartitionLoopRestorationFrameState::new(
        [
            TilePartitionLoopRestorationPlaneTool::None,
            TilePartitionLoopRestorationPlaneTool::Switchable,
            TilePartitionLoopRestorationPlaneTool::None,
        ],
        [false, true, false],
        [0, 128, 0],
    );

    let payload: [u8; 0] = [];
    let work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let before = work_unit.cdf().tile_cdfs().clone();
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = TilePartitionLoopRestorationState::Frame(invalid_state);

    let err = GeneralIntraPartitionTreeCursor::new_with_bytes(
        &work_unit,
        &payload,
        facts,
        DecodeLimits::DEFAULT,
        TileTraversalStorage::default(),
    )
    .err()
    .unwrap();

    assert!(matches!(
        err,
        TilePartitionTraversalError::Unsupported(
            TilePartitionTraversalUnsupported::ReadLoopRestoration
        )
    ));
    assert_eq!(work_unit.cdf().tile_cdfs(), &before);
}

#[test]
fn inactive_frame_level_wiener_ns_advances_current_cursor_without_source_output() {
    let payload = [0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_level_wiener_ns(256);

    let (frontiers, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(frontiers[0].symbol_count, 2);
    assert_eq!(output.symbols.symbol_count(), 2);
    assert!(output.symbols.consumed_bits().get() > 0);
    assert!(output.storage.active_source_blocks.is_empty());
    assert!(output.storage.unit_filters.is_empty());
}

#[test]
fn current_cursor_retains_active_frame_level_wiener_ns_source_blocks() {
    let payload = [0xFF, 0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_level_wiener_ns(256);

    let (_, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(output.storage.active_source_blocks.len(), 5);
    assert_eq!(
        output.storage.active_source_blocks[0],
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
fn current_cursor_retains_active_frame_level_pc_wiener_source_blocks() {
    let payload = [0xFF, 0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_level_pc_wiener(256);

    let (_, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(output.storage.active_source_blocks.len(), 5);
    assert!(
        output
            .storage
            .active_source_blocks
            .iter()
            .all(|block| block.restoration_type == LrUnitRestorationType::PcWiener)
    );
}

#[test]
fn wiener_ns_unit_filter_reads_use_bank_for_merged_units_after_bank_growth() {
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut state = WienerNsUnitFilterState::default();
    let zero_payload = [0x00; 2048];
    let one_payload = [0xFF; 32];
    let config = SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled);

    for expected_bank_size in 1..=2 {
        let mut symbols =
            SymbolDecoder::with_base_and_config(&zero_payload, ByteOffset::new(0), config).unwrap();

        read_wiener_ns_unit_filter(1, &mut cdfs, &mut symbols, &mut state).unwrap();

        assert_eq!(state.bank_size[1], expected_bank_size);
    }

    let mut symbols =
        SymbolDecoder::with_base_and_config(&one_payload, ByteOffset::new(0), config).unwrap();
    let before = symbols.symbol_count();

    read_wiener_ns_unit_filter(1, &mut cdfs, &mut symbols, &mut state).unwrap();

    assert_eq!(
        symbols.symbol_count() - before,
        2,
        "merged_param plus one use_bank literal must be consumed for bank_size == 2"
    );
    assert_eq!(state.bank_size[1], 2);
}

#[test]
fn active_lr_source_blocks_track_stripe_bounds() {
    let payload = [0xFF, 0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_64X64);
    facts.loop_restoration = frame_level_wiener_ns(256);

    let (_, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(output.storage.active_source_blocks.len(), 5);
    let second_stripe = output
        .storage
        .active_source_blocks
        .iter()
        .find(|block| block.y == 56 && block.x == 0)
        .unwrap();
    assert_eq!(second_stripe.y, 56);
    assert_eq!(second_stripe.luma_stripe_start_y, 56);
    assert_eq!(second_stripe.luma_stripe_end_y, 119);
}

#[test]
fn active_lr_source_bounds_clamp_to_tile_when_loopfilters_across_tiles_disabled() {
    let payload = [0xFF, 0x00, 0x80];
    let mut work_unit = make_work_unit_at(&payload, CdfUpdateMode::Enabled, 0..32, 0..32);
    let mut facts = frame(BLOCK_32X32);
    facts.disable_loopfilters_across_tiles = true;
    facts.loop_restoration = frame_level_wiener_ns(256);

    let (_, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(output.storage.active_source_blocks.len(), 3);
    assert_eq!(output.storage.active_source_blocks[0].luma_end_x, 127);
    assert_eq!(output.storage.active_source_blocks[0].luma_end_y, 127);
}

#[test]
fn current_cursor_honors_zero_step_limit_before_lr_symbol() {
    let payload = [0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let before = work_unit.cdf().tile_cdfs().clone();
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_level_wiener_ns(256);

    let err = expect_tree_error(run_first_superblock(
        &payload,
        &mut work_unit,
        facts,
        DecodeLimits::unlimited().with_max_tile_partition_steps(DecodeLimitThreshold::Max(0)),
    ));

    assert!(
        matches!(&err, GeneralIntraTreeWalkError::Traversal(_)),
        "expected traversal limit error, got {err:?}"
    );
    if let GeneralIntraTreeWalkError::Traversal(err) = err {
        assert_max_tile_partition_steps_limit(&err, 1);
    }
    assert_eq!(work_unit.cdf().tile_cdfs(), &before);
}

#[test]
fn current_cursor_retains_sdp_chroma_lr_source_blocks() {
    let payload = encode_symbol_sequence(&[
        (
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 12,
            },
            0,
        ),
        (TileCdfSelector::UseWienerNs, 1),
    ]);
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_64X64);
    facts.enable_sdp = true;
    facts.loop_restoration = frame_level_chroma_wiener_ns(256);

    let (_, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert!(!output.storage.active_source_blocks.is_empty());
    assert!(
        output
            .storage
            .active_source_blocks
            .iter()
            .all(|block| block.plane == 1)
    );
}

#[test]
fn current_cursor_advances_every_covered_inactive_wiener_ns_unit() {
    let payload = [0x00; 12];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_128X128);
    facts.loop_restoration = frame_level_wiener_ns(64);

    let (frontiers, output) =
        run_first_superblock(&payload, &mut work_unit, facts, DecodeLimits::DEFAULT).unwrap();

    assert_eq!(frontiers[0].symbol_count, 5);
    assert_eq!(output.symbols.symbol_count(), 5);
    assert!(output.storage.active_source_blocks.is_empty());
}

#[test]
fn frame_level_wiener_ns_rejects_invalid_unit_size_before_partition_read() {
    let payload = [0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let mut facts = frame(BLOCK_32X32);
    facts.loop_restoration = frame_level_wiener_ns(0);

    let err = expect_tree_error(run_first_superblock(
        &payload,
        &mut work_unit,
        facts,
        DecodeLimits::DEFAULT,
    ));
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
fn disabled_cdf_update_preserves_rows_while_advancing_symbols() {
    let payload = [0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Disabled);
    let before = work_unit.cdf().tile_cdfs().clone();

    let (_, output) = run_first_superblock(
        &payload,
        &mut work_unit,
        frame(BLOCK_32X32),
        DecodeLimits::DEFAULT,
    )
    .unwrap();

    assert_eq!(output.symbols.symbol_count(), 1);
    assert_eq!(work_unit.cdf().tile_cdfs(), &before);
}

#[test]
fn unsupported_gates_are_explicit() {
    let mut extended_sdp = frame(BLOCK_32X32);
    extended_sdp.enable_extended_sdp = true;
    extended_sdp.frame_is_intra = false;
    let payload = [0x00, 0x80];
    let work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    assert!(
        GeneralIntraPartitionTreeCursor::new_with_bytes(
            &work_unit,
            &payload,
            extended_sdp,
            DecodeLimits::DEFAULT,
            TileTraversalStorage::default()
        )
        .is_ok()
    );

    let mut read_lr = frame(BLOCK_32X32);
    read_lr.loop_restoration = TilePartitionLoopRestorationState::UnsupportedReadLrSyntax;
    assert_cursor_unsupported(
        read_lr,
        TilePartitionTraversalUnsupported::ReadLoopRestoration,
    );

    let mut inter = frame(BLOCK_32X32);
    inter.frame_is_intra = false;
    assert!(
        GeneralIntraPartitionTreeCursor::new_with_bytes(
            &work_unit,
            &payload,
            inter,
            DecodeLimits::DEFAULT,
            TileTraversalStorage::default()
        )
        .is_ok()
    );
}

#[test]
fn arithmetic_and_invalid_subsize_errors_are_typed() {
    let add = checked_add("r", usize::MAX, 1).unwrap_err();
    assert!(matches!(
        add,
        TilePartitionTraversalError::CoordinateOverflow {
            coordinate: "r",
            base: usize::MAX,
            offset: 1
        }
    ));

    let scaled = checked_scaled_add("c", 0, usize::MAX, 2).unwrap_err();
    assert!(matches!(
        scaled,
        TilePartitionTraversalError::CoordinateOffsetOverflow {
            coordinate: "c",
            left: usize::MAX,
            right: 2
        }
    ));

    let invalid =
        valid_subsize(PartitionType::Vert, BlockSize::new(BLOCK_4X8).unwrap()).unwrap_err();
    assert!(matches!(
        invalid,
        TilePartitionTraversalError::InvalidPartitionSubsize {
            partition: PartitionType::Vert,
            b_size: BLOCK_4X8,
        }
    ));
}

#[test]
fn max_tile_partition_steps_limit_bounds_frontier_steps() {
    let payload = [0xFF, 0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let err = expect_tree_error(run_first_superblock(
        &payload,
        &mut work_unit,
        frame(BLOCK_32X32),
        DecodeLimits::unlimited().with_max_tile_partition_steps(DecodeLimitThreshold::Max(1)),
    ));

    assert!(
        matches!(&err, GeneralIntraTreeWalkError::Traversal(_)),
        "expected traversal limit error, got {err:?}"
    );
    if let GeneralIntraTreeWalkError::Traversal(err) = err {
        assert_max_tile_partition_steps_limit(&err, 2);
    }
}

#[test]
fn max_tile_count_limit_does_not_bound_frontier_steps() {
    let payload = [0xFF, 0x00, 0x80];
    let mut work_unit = make_work_unit(&payload, CdfUpdateMode::Enabled);
    let (frontiers, _) = run_first_superblock(
        &payload,
        &mut work_unit,
        frame(BLOCK_32X32),
        DecodeLimits::unlimited()
            .with_max_tile_count(DecodeLimitThreshold::Max(1))
            .with_max_tile_partition_steps(DecodeLimitThreshold::Max(64)),
    )
    .unwrap();

    assert!(frontiers.len() > 1);
}

#[test]
fn partition_cdf_plane_matches_avm_chroma_part_plane_one() {
    assert_eq!(partition_cdf_plane(PartitionTreeType::Shared), 0);
    assert_eq!(partition_cdf_plane(PartitionTreeType::LumaPart), 0);
    assert_eq!(partition_cdf_plane(PartitionTreeType::ChromaPart), 1);
}
