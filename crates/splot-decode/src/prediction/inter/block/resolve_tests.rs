// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::GmType;

use super::super::super::find_mv_stack::NeighbourMvGrid;
use super::super::super::read_mv::{MV_PRECISION_ONE_PEL, MV_PRECISION_QUARTER_PEL};
use super::super::super::tests::parse_inter_core_for_validation;
use super::*;

const GLOBAL_ROTZOOM_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-2frame-global-rotzoom-64x64-q80.ivf"
);
const MI_DIM: usize = 32;

/// A frame core whose references 0 and 1 code a sub-sample `ROTZOOM` model.
fn rotzoom_core() -> FrameHeaderCore {
    let (_, mut core, _) = parse_inter_core_for_validation(GLOBAL_ROTZOOM_FIXTURE).unwrap();
    let tail = core.inter_tail.as_mut().expect("fixture has an inter tail");
    for (model, translation) in tail
        .global_motion
        .references
        .iter_mut()
        .zip([(3, -5), (-7, 9)])
    {
        model.gm_type = GmType::RotZoom;
        model.gm_params = [
            translation.0 << 14,
            translation.1 << 13,
            1 << 16,
            0,
            0,
            1 << 16,
        ];
    }
    core
}

/// The vectors `y_mode` resolves to with no neighbours, at a frame precision
/// of a quarter sample and a block precision of one sample, with the global
/// MVs of the block at both precisions.
fn resolve_without_neighbours(
    y_mode: CompoundMode,
) -> ([MotionVector; 2], [MotionVector; 2], [MotionVector; 2]) {
    let core = rotzoom_core();
    let block = MvBlockContext {
        mi_row: 8,
        mi_col: 8,
        bw4: 4,
        bh4: 4,
        sb_h4: 16,
        ref_frame0: 0,
        ref_frame1: Some(1),
        mi_rows: MI_DIM,
        mi_cols: MI_DIM,
    };
    let compound = CompoundMotionSyntax {
        y_mode,
        ref_frame1: 1,
        skip_mode: false,
        use_optflow: false,
        local_warp: false,
        ref_mv_idx: 0,
        independent_idx: y_mode.has_second_drl().then_some([0, 0]),
        mvd: [MotionVector::ZERO; 2],
        joint: None,
        jmvd_scale_mode: 0,
        temporal_allowed: true,
        temporal_first: [false; 2],
        use_refinemv: false,
        refinemv_switchable: false,
    };
    let syntax = InterBlockSyntax {
        motion: InterMotionSyntax::Compound(compound),
        interp: ReconInterpolationFilter::EightTap,
        precision: BlockPrecisionRecord::explicit(MV_PRECISION_ONE_PEL),
        skip: false,
        use_amvd: false,
        tip_size_16x16: false,
        blend: mc::CompoundBlend::average_with_implicit_mask(false),
    };
    let mut grid = NeighbourMvGrid::new_for_tile(0..MI_DIM, 0..MI_DIM).unwrap();
    let order_hints = [Some(0), Some(0)];
    let state = MvResolutionState {
        #[cfg(feature = "block-evidence")]
        evidence: None,
        grid: &mut grid,
        ref_mv_bank: &mut None,
        warp_param_bank: &mut WarpParamBank::new(),
        ibc_local: None,
        core: &core,
        temporal: None,
        order_hints: OrderHintMvContext::new(1, &order_hints, 0),
        drl_reorder: DrlReorder::Disabled,
        max_drl_bits_minus_1: 0,
        frame_precision: MV_PRECISION_QUARTER_PEL,
        tile_offset: ByteOffset::new(0),
        sb_h4: block.sb_h4,
        mi_rows: MI_DIM,
        mi_cols: MI_DIM,
    };
    let mv = compound_motion(&block, &syntax, &compound, &state)
        .unwrap()
        .mv;
    let global = |precision| [0, 1].map(|r| global_motion_mv(&core, r, &block, precision));
    (
        mv,
        global(MV_PRECISION_QUARTER_PEL),
        global(MV_PRECISION_ONE_PEL),
    )
}

/// § 7.12.2.1: `GlobalMvs` take `FrameMvPrecision`, so the NEAR list of a
/// `NEAR_NEWMV` block that codes a coarser `MvPrecision` keeps the
/// quarter-sample global MV its second-DRL stack offers.
#[test]
fn near_newmv_near_list_takes_the_frame_precision_global_mv() {
    let (mv, frame_global, block_global) = resolve_without_neighbours(CompoundMode::NearNew);

    assert_ne!(frame_global[0], block_global[0]);
    assert_eq!(mv[0], frame_global[0]);
}

/// § 7.12.2.20: the paired stack's extra-search candidate is the same
/// frame-precision pair, so `NEW_NEARMV` keeps it on its NEAR list.
#[test]
fn new_nearmv_near_list_takes_the_frame_precision_global_mv() {
    let (mv, frame_global, block_global) = resolve_without_neighbours(CompoundMode::NewNear);

    assert_ne!(frame_global[1], block_global[1]);
    assert_eq!(mv[1], frame_global[1]);
}

#[test]
fn local_intrabc_replays_chroma_partition_padding_in_leaf_order() {
    use crate::bitstream::tile_payload::{BlockSize, PartitionTreeType, TilePartitionCall};
    use crate::filters::wienerns_lr::intrabc_mv_valid::TileLocalIbcState;

    let core = rotzoom_core();
    let mut grid = NeighbourMvGrid::new_for_tile(0..MI_DIM, 0..MI_DIM).unwrap();
    let mut ibc = TileLocalIbcState::new(0..16, 0..16, 32, false).unwrap();
    let mut state = MvResolutionState {
        #[cfg(feature = "block-evidence")]
        evidence: None,
        grid: &mut grid,
        ref_mv_bank: &mut None,
        warp_param_bank: &mut WarpParamBank::new(),
        ibc_local: Some(&mut ibc),
        core: &core,
        temporal: None,
        order_hints: OrderHintMvContext::new(1, &[], 0),
        drl_reorder: DrlReorder::Disabled,
        max_drl_bits_minus_1: 0,
        frame_precision: MV_PRECISION_QUARTER_PEL,
        tile_offset: ByteOffset::new(0),
        sb_h4: 32,
        mi_rows: MI_DIM,
        mi_cols: MI_DIM,
    };
    let block = BlockSize::new(BLOCK_64X64).unwrap();
    let mut entries = [
        (0, 16, PartitionTreeType::LumaPart),
        (16, 0, PartitionTreeType::ChromaPart),
    ]
    .map(|(row, col, tree)| {
        let call = TilePartitionCall::root(row, col, block, true).with_tree_type(tree);
        tile::ReconRowEntry::new(
            DecodedLeafPublication::new(call, block, 31),
            EntryState::OutOfFrame,
        )
    });

    resolve_parsed_leaves_inner::<true>(
        &[tile::ReconSuperblock {
            origin: [0, 0],
            entries: 0..entries.len(),
            allow_extra_ibc_range: false,
            bru_inactive: false,
        }],
        &mut entries,
        &mut [],
        &mut state,
    )
    .unwrap();

    assert!(ibc.is_coded(16, 0));
    assert_eq!(ibc.buffers().cur(), (1, 0));
    assert_eq!(ibc.buffers().stored()[1], Some((0, 1)));
}

/// § 7.12.2.1: a `TIP_FRAME` block whose `YMode` is forced to `GLOBALMV` by
/// `SEG_LVL_SKIP` or `SEG_LVL_GLOBALMV` (§ 5.20.5) resolves to a zero MV,
/// carries no global warp model, and does not record `global_mv`. Comparing
/// `tip_ref = false` against `tip_ref = true` on ref 0 (non-identity RotZoom)
/// distinguishes the explicit TIP guards from `global_motion_model`'s identity
/// fallback.
#[test]
fn tip_globalmv_resolves_to_zero_mv_without_global_warp() {
    let core = rotzoom_core();
    let resolve_case = |ref_frame0: i8, tip_ref: bool| {
        let block = MvBlockContext {
            mi_row: 8,
            mi_col: 8,
            bw4: 8,
            bh4: 8,
            sb_h4: 16,
            ref_frame0,
            ref_frame1: None,
            mi_rows: MI_DIM,
            mi_cols: MI_DIM,
        };
        let single = SingleMotionSyntax {
            mode: SINGLE_MODE_GLOBALMV,
            tip_ref,
            ref_mv_idx: 0,
            mvd: MotionVector::ZERO,
            use_temporal_first: false,
        };
        let syntax = InterBlockSyntax {
            motion: InterMotionSyntax::Single(single),
            interp: ReconInterpolationFilter::EightTapSharp,
            precision: BlockPrecisionRecord::most_probable(MV_PRECISION_QUARTER_PEL),
            skip: true,
            use_amvd: false,
            tip_size_16x16: tip_ref,
            blend: mc::CompoundBlend::default(),
        };
        let mut grid = NeighbourMvGrid::new_for_tile(0..MI_DIM, 0..MI_DIM).unwrap();
        let leaf = grid.record_flags(8, 8, 8, 8, syntax.flag_syntax(ref_frame0));
        let order_hints = [Some(0), Some(2)];
        let mut state = MvResolutionState {
            #[cfg(feature = "block-evidence")]
            evidence: None,
            grid: &mut grid,
            ref_mv_bank: &mut None,
            warp_param_bank: &mut WarpParamBank::new(),
            ibc_local: None,
            core: &core,
            temporal: None,
            order_hints: OrderHintMvContext::new(1, &order_hints, 0),
            drl_reorder: DrlReorder::Disabled,
            max_drl_bits_minus_1: 0,
            frame_precision: MV_PRECISION_QUARTER_PEL,
            tile_offset: ByteOffset::new(0),
            sb_h4: block.sb_h4,
            mi_rows: MI_DIM,
            mi_cols: MI_DIM,
        };

        let resolved = resolve_inter_block(&block, &syntax, leaf, &mut state, |r, _| r).unwrap();
        let stack = single_mv_stack(&block, tip_ref, false, &state, 0);
        let InterMotionSyntax::Single(ref single) = syntax.motion else {
            unreachable!("syntax holds single motion");
        };
        let single_mv = single_mode_mv(single, &stack, (syntax.precision, false), &block, &state);
        let leaf = grid.planes().leaves[1];
        let global_mv = [0, 1].map(|list| leaf.global_mv_lists() & (1 << list) != 0);
        (resolved, single_mv, global_mv)
    };

    let (regular, regular_single_mv, regular_global_mv) = resolve_case(0, false);
    assert_ne!(regular.mv[0], MotionVector::ZERO);
    assert!(regular.warp_params[0].is_some());
    assert_eq!(regular_single_mv, regular.mv[0]);
    assert_eq!(regular_global_mv, [true, false]);

    for ref_frame0 in [0, TIP_REF_FRAME] {
        let (tip, tip_single_mv, tip_global_mv) = resolve_case(ref_frame0, true);
        assert_eq!(tip.mv, [MotionVector::ZERO, MotionVector::ZERO]);
        assert_eq!(tip.warp_params, [None, None]);
        assert_eq!(tip_single_mv, MotionVector::ZERO);
        assert_eq!(tip_global_mv, [false, false]);
    }
}
