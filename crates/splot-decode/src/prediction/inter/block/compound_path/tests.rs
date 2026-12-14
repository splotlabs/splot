// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{FrameCdfSubset, symbol_decoder};
use crate::filters::deblock::DeblockSubPuSize;
use crate::prediction::inter::block::temporal::temporal_motion_block;
use crate::prediction::inter::compound::CompoundBlockSyntax;
use crate::prediction::inter::find_mv_stack::{
    CompoundMvCandidate, CompoundMvStack, find_mode_ctx,
};
use splot_core::headers::frame::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
use splot_core::symbol::{CdfUpdateMode, Symbol};
use splot_core::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};

const TILE_OFFSET: ByteOffset = ByteOffset::new(0);
const INTER_64X64_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../../tests/conformance/vectors/valid/syn-2frame-inter-64x64.ivf"
);

fn facts(
    reference: &InterReferenceState<u8>,
    ref_frame_idx: &[u32],
    current_order_hint: u32,
    num_total_refs: usize,
) -> FrameRefFacts {
    FrameRefFacts::from_parts(
        Some((64, 64)),
        false,
        current_order_hint,
        reference,
        ref_frame_idx,
        num_total_refs,
    )
}

fn reference_size(
    reference: &InterReferenceState<u8>,
    ref_frame_idx: &[u32],
    index: i8,
) -> crate::Result<(CompoundOrderHint, u32, u32)> {
    facts(reference, ref_frame_idx, 0, 0).size(index)
}

fn sized_order_hints(hints: &[u32], width: u32, height: u32) -> InterReferenceState<u8> {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.header_state = ReferenceHeaderState::empty(hints.len());
    for (i, &oh) in hints.iter().enumerate() {
        reference.header_state.slots[i] =
            RefSlotState::Valid(RefSlotFacts::minimal(width, height, oh));
    }
    reference
}

fn order_hints(hints: &[u32]) -> InterReferenceState<u8> {
    sized_order_hints(hints, 64, 64)
}

fn compound_syntax(y_mode: CompoundMode, use_optflow: bool) -> CompoundBlockSyntax {
    CompoundBlockSyntax {
        y_mode,
        use_optflow,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    }
}

fn encode_syms(syms: &[(TileCdfSelector, u8)], trailing_bool: Option<bool>) -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut enc = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    );
    for &(sel, val) in syms {
        tile.with_row_mut(sel, |row| enc.write_symbol_u16(row, Symbol::new(val)))
            .unwrap()
            .unwrap();
    }
    if let Some(b) = trailing_bool {
        enc.write_bool(b).unwrap();
    }
    enc.finish().unwrap().into_bytes()
}

fn encode_wedge_compound_blend() -> Vec<u8> {
    encode_syms(
        &[
            (TileCdfSelector::CompGroupIdx { ctx: 0 }, 1),
            (TileCdfSelector::CompoundType, 0),
            (TileCdfSelector::WedgeQuad, 0),
            (TileCdfSelector::WedgeAngle { quad: 0 }, 0),
            (TileCdfSelector::WedgeDist2, 0),
        ],
        Some(true),
    )
}

fn encode_compound_flag(selector: TileCdfSelector, enabled: bool) -> Vec<u8> {
    encode_syms(&[(selector, u8::from(enabled))], None)
}

fn compound_motion_grid_and_block(
    mv0: MotionVector,
    mv1: MotionVector,
) -> (NeighbourMvGrid, MvBlockContext) {
    let mut grid = NeighbourMvGrid::new(16, 16).unwrap();
    grid.record_compound_block(
        0,
        0,
        2,
        2,
        0,
        1,
        true,
        true,
        mv0,
        mv1,
        false,
        0,
        false,
        false,
        mc::CWP_EQUAL,
        false,
        BlockPrecisionRecord::default(),
        [None, None],
    );
    let block = MvBlockContext {
        mi_row: 0,
        mi_col: 2,
        bw4: 2,
        bh4: 2,
        sb_h4: 32,
        ref_frame0: 0,
        ref_frame1: Some(1),
        mi_rows: 16,
        mi_cols: 16,
    };
    (grid, block)
}

fn compound_motion_contexts() -> (
    crate::prediction::inter::find_mv_stack::ModeContext,
    BlockNeighbourContext,
) {
    let (grid, block) = compound_motion_grid_and_block(MotionVector::ZERO, MotionVector::ZERO);
    (
        find_mode_ctx(&grid, &block),
        block_neighbour_ctx(&grid, &block),
    )
}

#[test]
fn refinemv_deblock_subpu_geometry_preserves_rectangular_blocks() {
    assert_eq!(
        compound_deblock_sub_pu_size(false, true, 32, 32),
        Some(DeblockSubPuSize::new(16, 16))
    );
    assert_eq!(
        compound_deblock_sub_pu_size(false, true, 8, 32),
        Some(DeblockSubPuSize::new(8, 16))
    );
    assert_eq!(
        compound_deblock_sub_pu_size(false, true, 32, 8),
        Some(DeblockSubPuSize::new(16, 8))
    );
}

#[test]
fn optflow_deblock_subpu_geometry_takes_precedence_over_refinemv() {
    assert_eq!(
        compound_deblock_sub_pu_size(true, true, 8, 16),
        Some(DeblockSubPuSize::square(8))
    );
}

#[test]
fn skip_mode_reference_pair_accepts_the_active_reference_range() {
    assert_eq!(
        checked_skip_mode_reference_pair((0, 0), 1, TILE_OFFSET).unwrap(),
        (0, 0)
    );
    assert_eq!(
        checked_skip_mode_reference_pair((0, 6), 7, TILE_OFFSET).unwrap(),
        (0, 6)
    );
}

#[test]
fn skip_mode_reference_pair_rejects_out_of_range_state_as_malformed_syntax() {
    for (pair, invalid) in [((-1, 0), -1), ((0, -1), -1), ((1, 0), 1), ((0, 1), 1)] {
        let error = checked_skip_mode_reference_pair(pair, 1, TILE_OFFSET).unwrap_err();
        assert!(matches!(
            &error,
            crate::error::DecodeError::MalformedSource { issue }
                if issue.kind() == crate::DecodeSourceIssueKind::TilePayloadParseError
                    && issue.spec_section() == Some(SPEC_MODE_INFO)
                    && issue.message() == format!("reference-list index {invalid} is outside the active 1-entry reference map")
        ));
    }
}

#[test]
fn skip_mode_default_pair_treats_restricted_order_hint_as_zero_distance() {
    assert_eq!(
        skip_mode_default_pair(
            CompoundOrderHint::current(0),
            Some((CompoundOrderHint::Restricted, CompoundOrderHint::Value(1)))
        ),
        (0, 1)
    );
    assert_eq!(
        skip_mode_default_pair(CompoundOrderHint::current(0), None),
        (0, 0)
    );
}

#[test]
fn compound_local_warp_symbol_reports_localwarp_when_set() {
    let (_, neighbour_ctx) = compound_motion_contexts();
    let payload = encode_compound_flag(
        TileCdfSelector::UseLocalWarp {
            ctx: neighbour_ctx.use_local_warp_ctx(),
        },
        true,
    );
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&payload, TILE_OFFSET, CdfUpdateMode::Enabled);
    assert!(read_compound_motion_mode_syntax(
        &mut tile,
        &mut symbols,
        true,
        &neighbour_ctx
    ));
    symbols.exit_symbol().unwrap();
}

#[test]
fn compound_local_warp_derives_a_model_per_explicit_reference_list() {
    let (grid, mut block) = compound_motion_grid_and_block(
        MotionVector { row: 24, col: -8 },
        MotionVector { row: -16, col: 40 },
    );
    block.ref_frame1 = None;
    let models = compound_local_warp_models(
        &grid,
        &block,
        1,
        MotionVector { row: 24, col: -8 },
        MotionVector { row: -16, col: 40 },
    )
    .unwrap();
    assert!(models[0].is_some() && models[1].is_some());
}

#[test]
fn compound_warp_blend_forces_plain_average_but_keeps_masks() {
    let average = mc::CompoundBlend::average_with_implicit_mask(true);
    let plain = mc::CompoundBlend::Average {
        implicit_mask: false,
        cwp_weight: mc::CWP_EQUAL,
    };
    assert_eq!(
        compound_warp_blend(average, true, CompoundMode::NewNew),
        plain
    );
    assert_eq!(
        compound_warp_blend(average, false, CompoundMode::NewNew),
        average
    );
    let wedge = mc::CompoundBlend::Wedge {
        index: 3,
        sign: true,
    };
    assert_eq!(
        compound_warp_blend(wedge, true, CompoundMode::NewNew),
        wedge
    );
}

#[test]
fn compound_local_warp_motion_suppresses_cwp() {
    assert!(!compound_cwp_signal_allowed(
        true,
        CompoundCwpInput {
            y_mode: CompoundMode::NearNear,
            jmvd_scale_mode: 0,
            use_optflow: false,
            use_refinemv: false,
            motion_simple: false,
            ref_frame0: 0,
            ref_frame1: 1,
            blend: mc::CompoundBlend::default(),
        },
    ));
}

#[test]
fn compound_refinemv_suppresses_cwp_symbols() {
    assert!(!compound_cwp_signal_allowed(
        true,
        CompoundCwpInput {
            y_mode: CompoundMode::NearNear,
            jmvd_scale_mode: 0,
            use_optflow: false,
            use_refinemv: true,
            motion_simple: true,
            ref_frame0: 0,
            ref_frame1: 1,
            blend: mc::CompoundBlend::default(),
        },
    ));
}

#[test]
fn refine_all_requires_equal_weight_non_global_average() {
    let equal = mc::CompoundBlend::default();
    let unequal = equal.average_with_cwp_weight(12);
    let masked = mc::CompoundBlend::DiffWeighted { inverse: false };
    let mut c = compound_syntax(CompoundMode::NearNear, false);
    assert!(compound_all_opfl_block_allowed(c, 2, 2, equal));
    assert!(!compound_all_opfl_block_allowed(c, 1, 2, equal));
    assert!(!compound_all_opfl_block_allowed(c, 2, 2, unequal));
    assert!(!compound_all_opfl_block_allowed(c, 2, 2, masked));
    c.y_mode = CompoundMode::GlobalGlobal;
    assert!(!compound_all_opfl_block_allowed(c, 2, 2, equal));
}

#[test]
fn wedge_temporal_storage_keeps_only_a_dominant_reference() {
    let blend = mc::CompoundBlend::Wedge {
        index: 0,
        sign: false,
    };
    for (x, y, exp) in [
        (0, 0, [false, true]),
        (56, 0, [true, false]),
        (32, 24, [true, true]),
    ] {
        let got = crate::test_support::with_auto_backend!(backend => {
            wedge_temporal_allowed_lists(backend, blend, 64, 64, x, y)
        })
        .unwrap();
        assert_eq!(got, exp);
    }
}

#[test]
fn compound_opfl_near_near_uses_one_paired_drl_idx() {
    assert!(compound_reads_second_drl(compound_syntax(
        CompoundMode::NearNear,
        false
    )));
    assert!(!compound_reads_second_drl(compound_syntax(
        CompoundMode::NearNear,
        true
    )));
}

#[test]
fn compound_opfl_near_near_selects_the_indexed_paired_candidate() {
    let pairs = [
        [
            MotionVector { row: 8, col: 16 },
            MotionVector { row: -8, col: 24 },
        ],
        [
            MotionVector { row: -4, col: -149 },
            MotionVector { row: 4, col: 187 },
        ],
    ];
    let stack = CompoundMvStack::from_candidates(
        pairs
            .map(|mvs| CompoundMvCandidate {
                mvs,
                cwp_weight: mc::CWP_EQUAL,
            })
            .to_vec(),
    );
    assert_eq!(
        (stack.candidate(0).mvs, stack.candidate(1).mvs),
        (pairs[0], pairs[1])
    );
    let independent = core::cell::Cell::new(false);
    let selected = select_near_near_candidates(
        compound_reads_second_drl(compound_syntax(CompoundMode::NearNear, true)).then_some([0, 0]),
        1,
        |idx| stack.candidate(idx).mvs,
        |_| {
            independent.set(true);
            pairs[0]
        },
    );
    assert_eq!(selected, pairs[1]);
    assert!(!independent.get());
}

#[test]
fn frame_ref_facts_hints_bounds_and_projections() {
    let r7 = order_hints(&[9, 11, 10, 10, 10, 10, 10]);
    let exp_signs = [true, false, true, true, true, true, true];
    for count in 0..=7 {
        let signs = facts(&r7, &[0, 1, 2, 3, 4, 5, 6], 10, count)
            .distance_signs()
            .unwrap();
        assert_eq!(
            (&signs[..count], &signs[count..]),
            (&exp_signs[..count], &[true; 7][count..])
        );
    }

    let r3 = order_hints(&[9, 10, 11]);
    let ranked = facts(&r3, &[2, 0, 1], 10, 3);
    assert_eq!(
        (
            ranked.is_joint_context((0, 1)).unwrap(),
            ranked.is_joint_context((1, 2)).unwrap()
        ),
        (0, 1)
    );
    assert_eq!(
        facts(&order_hints(&[u32::MAX, 0]), &[0, 1], 127, 2)
            .is_joint_context((0, 1))
            .unwrap(),
        1
    );

    let r2 = order_hints(&[9, 11]);
    assert!(matches!(
        facts(&r2, &[0, 1], 10, 2).is_joint_context((2, 0)),
        Err(crate::error::DecodeError::ReferenceState {
            source: crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                index: 2,
                list_len: 2
            }
        })
    ));
    assert!(matches!(
        facts(&r2, &[2], 10, 1).is_joint_context((0, 0)),
        Err(crate::error::DecodeError::ReferenceState {
            source: crate::DecodeReferenceStateError::SlotOutOfRange {
                slot: 2,
                slot_count: 2
            }
        })
    ));

    let wide = order_hints(&[0x7fff_fffe, 0x8000_0002, u32::MAX]);
    let fw = facts(&wide, &[0, 1, 2], 0x8000_0000, 3);
    assert_eq!(&fw.backward()[..4], &[false, true, false, false]);
    assert_eq!(
        fw.distance_signs().unwrap(),
        [true, false, true, true, true, true, true]
    );

    let empty = InterReferenceState::<u8>::empty().unwrap();
    assert!(matches!(
        facts(&empty, &[], 10, 1).distance_signs(),
        Err(crate::error::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidInterReferenceMap
        })
    ));
    assert!(matches!(
        facts(&empty, &[0], 10, 1).distance_signs(),
        Err(crate::error::DecodeError::ReferenceState {
            source: crate::DecodeReferenceStateError::SlotOutOfRange {
                slot: 0,
                slot_count: 0
            }
        })
    ));

    let (_, mut core, _) =
        crate::prediction::inter::tests::parse_inter_core_for_validation(INTER_64X64_FIXTURE)
            .unwrap();
    let frame_size = core.frame_size.unwrap();
    let mut sized_ref = sized_order_hints(&[0, 0], frame_size.width, frame_size.height);
    assert!(
        FrameRefFacts::new(&core, &sized_ref, &[0, 1], 2)
            .sized_pair(0, 1)
            .unwrap()
            .is_some()
    );
    sized_ref.header_state.slots[0]
        .facts_mut()
        .unwrap()
        .order_hint = u32::MAX;
    assert_eq!(
        FrameRefFacts::new(&core, &sized_ref, &[0, 1], 2)
            .sized_pair(0, 1)
            .unwrap(),
        None
    );

    let mut no_size = core.clone();
    no_size.frame_size = None;
    assert!(matches!(
        FrameRefFacts::new(&no_size, &empty, &[], 0).sized_pair(0, 1),
        Err(crate::error::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::MissingFrameSize
        })
    ));
    no_size.frame_type = Some(FrameType::Switch);
    assert_eq!(
        FrameRefFacts::new(&no_size, &empty, &[], 0)
            .sized_pair(0, 1)
            .unwrap(),
        None
    );

    core.order_hint = Some(u32::MAX);
    assert_eq!(
        FrameRefFacts::new(&core, &empty, &[], 0).current,
        CompoundOrderHint::Value(i64::from(u32::MAX))
    );

    let hints = [9, 11, 13, 15, 17, 19, 21];
    let rh = order_hints(&hints);
    for (idx, exp) in hints.into_iter().enumerate() {
        assert_eq!(
            facts(&rh, &[0, 1, 2, 3, 4, 5, 6], 0, 0)
                .hint(idx as i8)
                .unwrap(),
            CompoundOrderHint::Value(i64::from(exp))
        );
    }
    let r1 = order_hints(&[9]);
    let expected_max_slot = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
    for (res, idx, len) in [
        (facts(&r1, &[0], 0, 0).hint(1).err(), 1, 1),
        (facts(&r1, &[0], 0, 0).hint(-1).err(), -1, 1),
    ] {
        assert!(
            matches!(res, Some(crate::error::DecodeError::ReferenceState { source: crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange { index, list_len } }) if (index, list_len) == (idx, len))
        );
    }
    assert!(matches!(
        facts(&r1, &[u32::MAX], 0, 0).hint(0),
        Err(crate::error::DecodeError::ReferenceState { source: crate::DecodeReferenceStateError::SlotOutOfRange { slot, slot_count: 1 } }) if slot == expected_max_slot
    ));
    assert!(matches!(
        reference_size(&empty, &[], 0),
        Err(crate::error::DecodeError::ReferenceState {
            source: crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                index: 0,
                list_len: 0
            }
        })
    ));
    assert!(matches!(
        reference_size(&empty, &[0], -1),
        Err(crate::error::DecodeError::ReferenceState {
            source: crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                index: -1,
                list_len: 1
            }
        })
    ));
    assert!(matches!(
        reference_size(&r1, &[u32::MAX], 0),
        Err(crate::error::DecodeError::ReferenceState { source: crate::DecodeReferenceStateError::SlotOutOfRange { slot, slot_count: 1 } }) if slot == expected_max_slot
    ));
    assert!(matches!(
        reference_size(&empty, &[0], 0),
        Err(crate::error::DecodeError::ReferenceState {
            source: crate::DecodeReferenceStateError::SlotOutOfRange {
                slot: 0,
                slot_count: 0
            }
        })
    ));

    let full_dom = sized_order_hints(&[u32::MAX, i32::MAX as u32 + 1], 64, 64);
    assert_eq!(
        reference_size(&full_dom, &[0, 1], 0).unwrap().0,
        CompoundOrderHint::Restricted
    );
    assert_eq!(
        reference_size(&full_dom, &[0, 1], 1).unwrap().0,
        CompoundOrderHint::Value(i64::from(i32::MAX) + 1)
    );
    assert_eq!(
        facts(&full_dom, &[0, 1], 0, 0).hint(0).unwrap(),
        CompoundOrderHint::Restricted
    );
    assert_eq!(
        facts(&full_dom, &[0, 1], 0, 0).hint(1).unwrap(),
        CompoundOrderHint::Value(i64::from(i32::MAX) + 1)
    );
    assert_eq!(
        CompoundOrderHint::Value(i64::from(i32::MAX) + 1)
            .relative_dist(CompoundOrderHint::current(i32::MAX as u32)),
        1
    );

    assert_eq!(
        facts(&order_hints(&[u32::MAX, 15]), &[0, 1], 10, 2)
            .furthest_future_ref()
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        facts(
            &order_hints(&[i32::MAX as u32 + 128, i32::MAX as u32 + 129]),
            &[0, 1],
            i32::MAX as u32,
            2
        )
        .furthest_future_ref()
        .unwrap(),
        Some(1)
    );
    let r_fut = order_hints(&[8, 15, 99]);
    assert_eq!(
        facts(&r_fut, &[0, 1, 2], 10, 2)
            .furthest_future_ref()
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        facts(&r_fut, &[0, 1, 2], 10, 3)
            .furthest_future_ref()
            .unwrap(),
        Some(2)
    );

    let current = CompoundOrderHint::current(10);
    let proj = compound_joint_mv_projection_from_order_hints(
        current,
        CompoundOrderHint::Value(200),
        CompoundOrderHint::Restricted,
    );
    assert_eq!(
        (proj.base_list, proj.first_dist, proj.second_dist),
        (1, 127, -127)
    );
    assert!(compound_references_same_side(
        current,
        CompoundOrderHint::Restricted,
        CompoundOrderHint::Value(0)
    ));
}

#[test]
fn compound_blend_interp_warp_cwp_refinemv_and_temporal_motion() {
    let payload = encode_wedge_compound_blend();
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut syms = symbol_decoder(&payload, TILE_OFFSET, CdfUpdateMode::Enabled);
    assert_eq!(
        read_compound_blend_syntax(
            &mut tile,
            &mut syms,
            CompoundBlendToolConfig {
                masked_enabled: true,
                implicit_mask: false
            },
            CompoundBlendInput {
                use_optflow: false,
                joint_amvd: false,
                switchable_refinemv_on: false,
                n4w: 2,
                n4h: 2,
                block_size_index: 3,
                comp_group_idx_ctx: 0
            },
            TILE_OFFSET,
        )
        .unwrap(),
        mc::CompoundBlend::Wedge {
            index: 0,
            sign: true
        }
    );
    for (use_optflow, joint_amvd, switchable_refinemv_on) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let mut t = FrameCdfSubset::from_defaults().tile_copy();
        let mut s = symbol_decoder(&payload, TILE_OFFSET, CdfUpdateMode::Enabled);
        let before = s.checkpoint();
        let blend = read_compound_blend_syntax(
            &mut t,
            &mut s,
            CompoundBlendToolConfig {
                masked_enabled: true,
                implicit_mask: true,
            },
            CompoundBlendInput {
                use_optflow,
                joint_amvd,
                switchable_refinemv_on,
                n4w: 2,
                n4h: 2,
                block_size_index: 3,
                comp_group_idx_ctx: 0,
            },
            TILE_OFFSET,
        )
        .unwrap();
        assert_eq!(
            (blend, s.checkpoint()),
            (mc::CompoundBlend::average_with_implicit_mask(true), before)
        );
    }

    let flag0 = encode_compound_flag(TileCdfSelector::UseLocalWarp { ctx: 0 }, false);
    let mut t = FrameCdfSubset::from_defaults().tile_copy();
    let mut s = symbol_decoder(&flag0, TILE_OFFSET, CdfUpdateMode::Enabled);
    let before = s.checkpoint();
    assert_eq!(
        resolve_compound_interp_filter(
            &mut t,
            &mut s,
            FrameInterpolationFilter::Switchable,
            true,
            true,
            0
        )
        .unwrap(),
        ReconInterpolationFilter::EightTapSharp
    );
    assert_eq!(s.checkpoint(), before);
    assert!(compound_needs_interp_filter(
        1,
        4,
        CompoundMode::GlobalGlobal,
        false
    ));
    assert!(!compound_needs_interp_filter(
        2,
        2,
        CompoundMode::GlobalGlobal,
        false
    ));

    let (mode_ctx, nctx) = compound_motion_contexts();
    assert!(mode_ctx.warp_sample_found && mode_ctx.warp_sample_found1);
    let p_lw = encode_compound_flag(
        TileCdfSelector::UseLocalWarp {
            ctx: nctx.use_local_warp_ctx(),
        },
        false,
    );
    let mut s_lw = symbol_decoder(&p_lw, TILE_OFFSET, CdfUpdateMode::Enabled);
    assert!(!read_compound_motion_mode_syntax(
        &mut FrameCdfSubset::from_defaults().tile_copy(),
        &mut s_lw,
        true,
        &nctx
    ));
    s_lw.exit_symbol().unwrap();

    let mut g_single = NeighbourMvGrid::new(16, 16).unwrap();
    g_single.record_block(
        0,
        0,
        2,
        2,
        true,
        0,
        None,
        true,
        MotionVector { row: 24, col: -8 },
        false,
        0,
        false,
        BlockPrecisionRecord::default(),
    );
    let blk = MvBlockContext {
        mi_row: 0,
        mi_col: 2,
        bw4: 2,
        bh4: 2,
        sb_h4: 32,
        ref_frame0: 0,
        ref_frame1: Some(1),
        mi_rows: 16,
        mi_cols: 16,
    };
    let models = compound_local_warp_models(
        &g_single,
        &blk,
        1,
        MotionVector { row: 24, col: -8 },
        MotionVector::ZERO,
    )
    .unwrap();
    assert!(models[0].is_some() && models[1].is_none());

    let avg = mc::CompoundBlend::average_with_implicit_mask(true);
    assert_eq!(
        compound_warp_blend(avg, false, CompoundMode::GlobalGlobal),
        mc::CompoundBlend::Average {
            implicit_mask: false,
            cwp_weight: mc::CWP_EQUAL
        }
    );
    assert_eq!(compound_warp_blend(avg, false, CompoundMode::NearNear), avg);
    assert_eq!(
        compound_warp_blend(
            avg.average_with_cwp_weight(12),
            false,
            CompoundMode::GlobalGlobal
        ),
        mc::CompoundBlend::average_with_implicit_mask(false).average_with_cwp_weight(12)
    );
    assert!(!compound_local_warp_signal_allowed(
        compound_syntax(CompoundMode::NewNew, true),
        2,
        2,
        false,
        REFINE_SWITCHABLE,
        true,
        || [true; 2]
    ));

    assert_eq!(
        project_joint_mvd(MotionVector { row: 96, col: -48 }, 1, 2),
        MotionVector { row: 48, col: -24 }
    );
    assert_eq!(
        project_joint_mvd(MotionVector { row: 96, col: -48 }, -1, 2),
        MotionVector { row: -48, col: 24 }
    );
    assert_eq!(
        scale_joint_projected_mvd(MotionVector { row: 10, col: 6 }, 1, true),
        MotionVector { row: 20, col: 12 }
    );
    assert_eq!(
        scale_joint_projected_mvd(MotionVector { row: 10, col: 6 }, 2, false),
        MotionVector { row: 10, col: 12 }
    );
    assert_eq!(
        scale_joint_projected_mvd(MotionVector { row: 10, col: 6 }, 4, false),
        MotionVector { row: 10, col: 3 }
    );

    assert!(compound_cwp_mode_allowed(CompoundMode::NearNear, 4));
    assert!(compound_cwp_mode_allowed(CompoundMode::JointNew, 0));
    assert!(!compound_cwp_mode_allowed(CompoundMode::JointNew, 1));
    assert!(!compound_cwp_mode_allowed(CompoundMode::NearNew, 0));
    assert!(!compound_cwp_signal_allowed(
        true,
        CompoundCwpInput {
            y_mode: CompoundMode::NearNear,
            jmvd_scale_mode: 0,
            use_optflow: true,
            use_refinemv: false,
            motion_simple: true,
            ref_frame0: 0,
            ref_frame1: 1,
            blend: mc::CompoundBlend::default(),
        }
    ));

    let mut c = compound_syntax(CompoundMode::NearNear, false);
    assert!(!compound_refinemv_is_switchable(c, REFINE_SWITCHABLE));
    c.y_mode = CompoundMode::NearNew;
    assert!(
        compound_refinemv_is_switchable(c, REFINE_SWITCHABLE)
            && !compound_refinemv_mode_allowed(c, REFINE_SWITCHABLE)
    );
    c.use_optflow = true;
    assert!(compound_refinemv_mode_allowed(c, REFINE_SWITCHABLE));
    c.y_mode = CompoundMode::JointNew;
    assert!(
        !compound_refinemv_is_switchable(c, REFINE_SWITCHABLE)
            && compound_refinemv_is_switchable(c, REFINE_ALL)
    );
    c.y_mode = CompoundMode::GlobalGlobal;
    c.use_optflow = false;
    assert!(!compound_refinemv_mode_allowed(c, REFINE_ALL));

    for (blend, exp) in [
        (mc::CompoundBlend::default(), true),
        (
            mc::CompoundBlend::Wedge {
                index: 0,
                sign: false,
            },
            false,
        ),
        (mc::CompoundBlend::DiffWeighted { inverse: false }, false),
    ] {
        assert_eq!(compound_refinemv_active_after_blend(true, blend), exp);
    }
    assert!(!compound_refinemv_active_after_blend(
        false,
        mc::CompoundBlend::default()
    ));

    let (g0, b0) = compound_motion_grid_and_block(MotionVector::ZERO, MotionVector::ZERO);
    let base = block_neighbour_ctx(&g0, &b0);
    assert_eq!(
        (base.use_local_warp_ctx(), base.use_extend_warp_ctx()),
        (0, 0)
    );
    let mut g_w = NeighbourMvGrid::new(16, 16).unwrap();
    g_w.record_compound_block(
        0,
        0,
        2,
        2,
        0,
        1,
        true,
        true,
        MotionVector::ZERO,
        MotionVector::ZERO,
        false,
        0,
        false,
        false,
        mc::CWP_EQUAL,
        false,
        BlockPrecisionRecord::default(),
        [
            Some([320, -640, 65_536 + 256, -128, 192, 65_536 - 320]),
            Some([-960, 480, 65_536 - 512, 96, -64, 65_536 + 448]),
        ],
    );
    let wctx = block_neighbour_ctx(&g_w, &b0);
    assert!(wctx.use_local_warp_ctx() > 0 && wctx.use_extend_warp_ctx() > 0);

    for (ctx, mode, opfl, enabled) in [
        (8, CompoundMode::NearNew, true, false),
        (8, CompoundMode::NearNew, true, true),
        (10, CompoundMode::NewNew, true, true),
        (6, CompoundMode::JointNew, false, false),
    ] {
        let p = encode_compound_flag(TileCdfSelector::UseRefinemv { ctx }, enabled);
        let mut s = symbol_decoder(&p, TILE_OFFSET, CdfUpdateMode::Enabled);
        assert_eq!(
            read_compound_use_refinemv_syntax(
                &mut FrameCdfSubset::from_defaults().tile_copy(),
                &mut s,
                mode,
                opfl
            ),
            enabled
        );
        s.exit_symbol().unwrap();
    }

    let reference = InterReferenceState::<u8>::empty().unwrap();
    let (mv0, mv1) = (
        MotionVector { row: 8, col: -16 },
        MotionVector { row: -24, col: 40 },
    );
    let records = |w, h, blend, warp_params| {
        let placed = PlacedInterBlock {
            luma: [16, 24, w, h].map(|v| v as u32),
            chroma_luma: [16, 24, w, h].map(|v| v as u32),
            predict_chroma: false,
            sub8x8_chroma: false,
            interintra_chroma: false,
            interintra_edges: [crate::pipeline::reconstruct::IntraEdgeAvailability::new(true, true);
                2],
            block: InterBlock {
                ref_frame0: 0,
                ref_frame1: Some(1),
                mv: mv0,
                mv1,
                interp: ReconInterpolationFilter::EightTap,
                warp_params,
                bawp: BawpSyntax::default(),
                interintra: None,
                compound_blend: blend,
                optflow_distances: None,
                residual: None,
            },
        };
        let mut recs = Vec::new();
        crate::test_support::with_auto_backend!(backend => {
            append_compound_temporal_motion(backend, &mut recs, &reference, &[0, 1], &placed, None, 64, 64, 9)
        }).unwrap();
        recs
    };
    let whole = temporal_motion_block(
        &reference,
        &[0, 1],
        6,
        4,
        4,
        6,
        64,
        64,
        9,
        0,
        Some(1),
        mv0,
        mv1,
        [None, None],
    );
    assert_eq!(
        records(16, 24, mc::CompoundBlend::default(), [None, None]),
        [whole]
    );
    let warp = Some([1 << 16, 0, 2 << 16, 0, 1 << 16, -(1 << 16)]);
    assert_eq!(
        records(16, 24, mc::CompoundBlend::default(), [warp, None]).len(),
        6
    );
    assert_eq!(
        records(16, 24, mc::CompoundBlend::default(), [None, warp]).len(),
        6
    );
    assert_eq!(
        records(
            16,
            16,
            mc::CompoundBlend::Wedge {
                index: 0,
                sign: false
            },
            [None, None]
        )
        .len(),
        4
    );
}

#[test]
fn wedge_dominant_lists_match_the_sample_count() {
    let sides = [8, 16, 32, 64];
    let mut seen = [0usize; 3];
    for (width, height) in sides.into_iter().flat_map(|w| sides.map(|h| (w, h))) {
        for (index, sign) in (0..68u8).flat_map(|i| [(i, false), (i, true)]) {
            for (x, y) in (0..height)
                .step_by(8)
                .flat_map(|y| (0..width).step_by(8).map(move |x| (x, y)))
            {
                let mut dominant = [0usize; 2];
                for row in splot_recon::wedge_mask_rows(width, height, usize::from(index), sign)
                    .unwrap()
                    .skip(y)
                    .take(8)
                {
                    for &mask in &row[x..x + 8] {
                        dominant[0] += usize::from(mask > 60);
                        dominant[1] += usize::from(mask < 4);
                    }
                }
                let want = if dominant[0] >= 60 {
                    [true, false]
                } else if dominant[1] >= 60 {
                    [false, true]
                } else {
                    [true; 2]
                };
                let got = crate::test_support::with_auto_backend!(backend => {
                    wedge_dominant_lists(backend, width, height, (index, sign), x, y)
                })
                .unwrap();
                assert_eq!(got, want, "{width}x{height} {index} {sign} {x},{y}");
                seen[usize::from(got[0]) + 2 * usize::from(got[1]) - 1] += 1;
            }
        }
    }
    assert!(seen.iter().all(|&c| c > 0));
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            wedge_dominant_lists(backend, 8, 8, (0, false), 8, 0)
        })
        .is_err()
    );
}
