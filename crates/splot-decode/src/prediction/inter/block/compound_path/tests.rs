// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{FrameCdfSubset, symbol_decoder};
use crate::error::DecodeError as DE;
use crate::filters::deblock::DeblockSubPuSize;
use crate::prediction::inter::block::temporal::temporal_motion_block;
use crate::prediction::inter::compound::CompoundBlockSyntax;
use crate::prediction::inter::find_mv_stack::{
    CompoundMvCandidate, CompoundMvStack, find_mode_ctx,
};
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use crate::{DecodeHeaderStateError as HE, DecodeReferenceStateError as RE};
use CompoundMode as CM;
use CompoundOrderHint as OH;
use mc::CompoundBlend as Blend;
use splot_core::headers::frame::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
use splot_core::symbol::{CdfUpdateMode, Symbol};

const TILE_OFFSET: ByteOffset = ByteOffset::new(0);
const INTER_64X64_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../../tests/conformance/vectors/valid/syn-2frame-inter-64x64.ivf"
);

fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

fn assert_ref_err(err: &DE, expected: &RE) {
    assert!(
        matches!(err, DE::ReferenceState { source } if source == expected),
        "got {err}"
    );
}

fn assert_hdr_err(err: &DE, expected: &HE) {
    assert!(
        matches!(err, DE::HeaderState { source } if source == expected),
        "got {err}"
    );
}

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
) -> crate::Result<(OH, u32, u32)> {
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

fn compound_syntax(y_mode: CM, use_optflow: bool) -> CompoundBlockSyntax {
    CompoundBlockSyntax {
        y_mode,
        use_optflow,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    }
}

fn cwp_input(use_optflow: bool, use_refinemv: bool, motion_simple: bool) -> CompoundCwpInput {
    CompoundCwpInput {
        y_mode: CM::NearNear,
        jmvd_scale_mode: 0,
        use_optflow,
        use_refinemv,
        motion_simple,
        ref_frame0: 0,
        ref_frame1: 1,
        blend: Blend::default(),
    }
}

fn read_blend(
    payload: &[u8],
    implicit_mask: bool,
    (use_optflow, joint_amvd, switchable_refinemv_on): (bool, bool, bool),
) -> (Blend, bool) {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut syms = symbol_decoder(payload, TILE_OFFSET, CdfUpdateMode::Enabled);
    let before = syms.checkpoint();
    let blend = read_compound_blend_syntax(
        &mut tile,
        &mut syms,
        CompoundBlendToolConfig {
            masked_enabled: true,
            implicit_mask,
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
    (blend, syms.checkpoint() == before)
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

fn encode_compound_flag(selector: TileCdfSelector, enabled: bool) -> Vec<u8> {
    encode_syms(&[(selector, u8::from(enabled))], None)
}

fn mv_block_at_col2() -> MvBlockContext {
    MvBlockContext {
        mi_row: 0,
        mi_col: 2,
        bw4: 2,
        bh4: 2,
        sb_h4: 32,
        ref_frame0: 0,
        ref_frame1: Some(1),
        mi_rows: 16,
        mi_cols: 16,
    }
}

fn compound_grid_with_warp(
    mv0: MotionVector,
    mv1: MotionVector,
    warp: [Option<[i32; 6]>; 2],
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
        warp,
    );
    (grid, mv_block_at_col2())
}

fn compound_motion_contexts() -> (
    crate::prediction::inter::find_mv_stack::ModeContext,
    BlockNeighbourContext,
) {
    let (grid, block) =
        compound_grid_with_warp(MotionVector::ZERO, MotionVector::ZERO, [None, None]);
    (
        find_mode_ctx(&grid, &block),
        block_neighbour_ctx(&grid, &block),
    )
}

fn decode_local_warp_flag(nctx: &BlockNeighbourContext, enabled: bool) -> bool {
    let payload = encode_compound_flag(
        TileCdfSelector::UseLocalWarp {
            ctx: nctx.use_local_warp_ctx(),
        },
        enabled,
    );
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut syms = symbol_decoder(&payload, TILE_OFFSET, CdfUpdateMode::Enabled);
    let res = read_compound_motion_mode_syntax(&mut tile, &mut syms, true, nctx);
    syms.exit_symbol().unwrap();
    res
}

#[test]
fn refinemv_deblock_subpu_geometry_preserves_rectangular_blocks() {
    for (w, h, ew, eh) in [(32, 32, 16, 16), (8, 32, 8, 16), (32, 8, 16, 8)] {
        assert_eq!(
            compound_deblock_sub_pu_size(false, true, w, h),
            Some(DeblockSubPuSize::new(ew, eh))
        );
    }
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
    for (pair, count) in [((0, 0), 1), ((0, 6), 7)] {
        assert_eq!(
            checked_skip_mode_reference_pair(pair, count, TILE_OFFSET).unwrap(),
            pair
        );
    }
}

#[test]
fn skip_mode_reference_pair_rejects_out_of_range_state_as_malformed_syntax() {
    for (pair, invalid) in [((-1, 0), -1), ((0, -1), -1), ((1, 0), 1), ((0, 1), 1)] {
        let error = checked_skip_mode_reference_pair(pair, 1, TILE_OFFSET).unwrap_err();
        assert!(matches!(
            &error,
            DE::MalformedSource { issue }
                if issue.kind() == crate::DecodeSourceIssueKind::TilePayloadParseError
                    && issue.spec_section() == Some(SPEC_MODE_INFO)
                    && issue.message() == format!("reference-list index {invalid} is outside the active 1-entry reference map")
        ));
    }
}

#[test]
fn skip_mode_default_pair_treats_restricted_order_hint_as_zero_distance() {
    assert_eq!(
        skip_mode_default_pair(OH::current(0), Some((OH::Restricted, OH::Value(1)))),
        (0, 1)
    );
    assert_eq!(skip_mode_default_pair(OH::current(0), None), (0, 0));
}

#[test]
fn compound_local_warp_symbol_reports_localwarp_when_set() {
    assert!(decode_local_warp_flag(&compound_motion_contexts().1, true));
}

#[test]
fn compound_warp_blend_forces_plain_average_but_keeps_masks() {
    let (avg, plain, wedge) = (
        Blend::average_with_implicit_mask(true),
        Blend::Average {
            implicit_mask: false,
            cwp_weight: mc::CWP_EQUAL,
        },
        Blend::Wedge {
            index: 3,
            sign: true,
        },
    );
    for (blend, warp, exp) in [(avg, true, plain), (avg, false, avg), (wedge, true, wedge)] {
        assert_eq!(compound_warp_blend(blend, warp, CM::NewNew), exp);
    }
}

#[test]
fn compound_local_warp_motion_suppresses_cwp() {
    assert!(!compound_cwp_signal_allowed(
        true,
        cwp_input(false, false, false)
    ));
}

#[test]
fn compound_refinemv_suppresses_cwp_symbols() {
    assert!(!compound_cwp_signal_allowed(
        true,
        cwp_input(false, true, true)
    ));
}

#[test]
fn refine_all_requires_equal_weight_non_global_average() {
    let (equal, c) = (Blend::default(), compound_syntax(CM::NearNear, false));
    for (syn, w, h, blend, exp) in [
        (c, 2, 2, equal, true),
        (c, 1, 2, equal, false),
        (c, 2, 2, equal.average_with_cwp_weight(12), false),
        (c, 2, 2, Blend::DiffWeighted { inverse: false }, false),
        (compound_syntax(CM::GlobalGlobal, false), 2, 2, equal, false),
    ] {
        assert_eq!(compound_all_opfl_block_allowed(syn, w, h, blend), exp);
    }
}

#[test]
fn wedge_temporal_storage_keeps_only_a_dominant_reference() {
    let blend = Blend::Wedge {
        index: 0,
        sign: false,
    };
    for (x, y, exp) in [
        (0, 0, [false, true]),
        (56, 0, [true, false]),
        (32, 24, [true, true]),
    ] {
        let got = crate::test_support::with_auto_backend!(backend => wedge_temporal_allowed_lists(backend, blend, 64, 64, x, y)).unwrap();
        assert_eq!(got, exp);
    }
}

#[test]
fn compound_opfl_near_near_uses_one_paired_drl_idx() {
    assert!(compound_reads_second_drl(compound_syntax(
        CM::NearNear,
        false
    )));
    assert!(!compound_reads_second_drl(compound_syntax(
        CM::NearNear,
        true
    )));
}

#[test]
fn compound_opfl_near_near_selects_the_indexed_paired_candidate() {
    let pairs = [[mv(8, 16), mv(-8, 24)], [mv(-4, -149), mv(4, 187)]];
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
        compound_reads_second_drl(compound_syntax(CM::NearNear, true)).then_some([0, 0]),
        1,
        |idx| stack.candidate(idx).mvs,
        |_| {
            independent.set(true);
            pairs[0]
        },
    );
    assert_eq!((selected, independent.get()), (pairs[1], false));
}

#[test]
fn frame_ref_facts_hints_bounds_and_projections() {
    let (r7, exp_signs) = (
        order_hints(&[9, 11, 10, 10, 10, 10, 10]),
        [true, false, true, true, true, true, true],
    );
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

    let (r2, empty) = (
        order_hints(&[9, 11]),
        InterReferenceState::<u8>::empty().unwrap(),
    );
    let wide = order_hints(&[0x7fff_fffe, 0x8000_0002, u32::MAX]);
    let fw = facts(&wide, &[0, 1, 2], 0x8000_0000, 3);
    assert_eq!(
        (&fw.backward()[..4], fw.distance_signs().unwrap()),
        (&[false, true, false, false][..], exp_signs)
    );
    assert_hdr_err(
        &facts(&empty, &[], 10, 1).distance_signs().unwrap_err(),
        &HE::InvalidInterReferenceMap,
    );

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
    assert_hdr_err(
        &FrameRefFacts::new(&no_size, &empty, &[], 0)
            .sized_pair(0, 1)
            .unwrap_err(),
        &HE::MissingFrameSize,
    );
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
        OH::Value(i64::from(u32::MAX))
    );

    let hints = [9, 11, 13, 15, 17, 19, 21];
    let (rh, r1) = (order_hints(&hints), order_hints(&[9]));
    for (idx, exp) in hints.into_iter().enumerate() {
        assert_eq!(
            facts(&rh, &[0, 1, 2, 3, 4, 5, 6], 0, 0)
                .hint(idx as i8)
                .unwrap(),
            OH::Value(i64::from(exp))
        );
    }
    let max_slot = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
    for (err, expected) in [
        (
            facts(&r2, &[0, 1], 10, 2)
                .is_joint_context((2, 0))
                .unwrap_err(),
            RE::ReferenceListIndexOutOfRange {
                index: 2,
                list_len: 2,
            },
        ),
        (
            facts(&r2, &[2], 10, 1)
                .is_joint_context((0, 0))
                .unwrap_err(),
            RE::SlotOutOfRange {
                slot: 2,
                slot_count: 2,
            },
        ),
        (
            facts(&empty, &[0], 10, 1).distance_signs().unwrap_err(),
            RE::SlotOutOfRange {
                slot: 0,
                slot_count: 0,
            },
        ),
        (
            facts(&r1, &[0], 0, 0).hint(1).unwrap_err(),
            RE::ReferenceListIndexOutOfRange {
                index: 1,
                list_len: 1,
            },
        ),
        (
            facts(&r1, &[0], 0, 0).hint(-1).unwrap_err(),
            RE::ReferenceListIndexOutOfRange {
                index: -1,
                list_len: 1,
            },
        ),
        (
            facts(&r1, &[u32::MAX], 0, 0).hint(0).unwrap_err(),
            RE::SlotOutOfRange {
                slot: max_slot,
                slot_count: 1,
            },
        ),
        (
            reference_size(&empty, &[], 0).unwrap_err(),
            RE::ReferenceListIndexOutOfRange {
                index: 0,
                list_len: 0,
            },
        ),
        (
            reference_size(&empty, &[0], -1).unwrap_err(),
            RE::ReferenceListIndexOutOfRange {
                index: -1,
                list_len: 1,
            },
        ),
        (
            reference_size(&r1, &[u32::MAX], 0).unwrap_err(),
            RE::SlotOutOfRange {
                slot: max_slot,
                slot_count: 1,
            },
        ),
        (
            reference_size(&empty, &[0], 0).unwrap_err(),
            RE::SlotOutOfRange {
                slot: 0,
                slot_count: 0,
            },
        ),
    ] {
        assert_ref_err(&err, &expected);
    }

    let (big, full_dom) = (
        i64::from(i32::MAX) + 1,
        sized_order_hints(&[u32::MAX, i32::MAX as u32 + 1], 64, 64),
    );
    assert_eq!(
        (
            reference_size(&full_dom, &[0, 1], 0).unwrap().0,
            reference_size(&full_dom, &[0, 1], 1).unwrap().0
        ),
        (OH::Restricted, OH::Value(big))
    );
    assert_eq!(
        (
            facts(&full_dom, &[0, 1], 0, 0).hint(0).unwrap(),
            facts(&full_dom, &[0, 1], 0, 0).hint(1).unwrap()
        ),
        (OH::Restricted, OH::Value(big))
    );
    assert_eq!(
        OH::Value(big).relative_dist(OH::current(i32::MAX as u32)),
        1
    );

    let r_fut = order_hints(&[8, 15, 99]);
    for (f, exp) in [
        (
            facts(&order_hints(&[u32::MAX, 15]), &[0, 1], 10, 2),
            Some(1),
        ),
        (
            facts(
                &order_hints(&[i32::MAX as u32 + 128, i32::MAX as u32 + 129]),
                &[0, 1],
                i32::MAX as u32,
                2,
            ),
            Some(1),
        ),
        (facts(&r_fut, &[0, 1, 2], 10, 2), Some(1)),
        (facts(&r_fut, &[0, 1, 2], 10, 3), Some(2)),
    ] {
        assert_eq!(f.furthest_future_ref().unwrap(), exp);
    }

    let current = OH::current(10);
    let proj =
        compound_joint_mv_projection_from_order_hints(current, OH::Value(200), OH::Restricted);
    assert_eq!(
        (proj.base_list, proj.first_dist, proj.second_dist),
        (1, 127, -127)
    );
    assert!(compound_references_same_side(
        current,
        OH::Restricted,
        OH::Value(0)
    ));
}

#[test]
fn compound_blend_interp_warp_cwp_refinemv_and_temporal_motion() {
    let payload = encode_syms(
        &[
            (TileCdfSelector::CompGroupIdx { ctx: 0 }, 1),
            (TileCdfSelector::CompoundType, 0),
            (TileCdfSelector::WedgeQuad, 0),
            (TileCdfSelector::WedgeAngle { quad: 0 }, 0),
            (TileCdfSelector::WedgeDist2, 0),
        ],
        Some(true),
    );
    assert_eq!(
        read_blend(&payload, false, (false, false, false)).0,
        Blend::Wedge {
            index: 0,
            sign: true
        }
    );
    for flags in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        assert_eq!(
            read_blend(&payload, true, flags),
            (Blend::average_with_implicit_mask(true), true)
        );
    }

    let flag0 = encode_compound_flag(TileCdfSelector::UseLocalWarp { ctx: 0 }, false);
    let (mut t, mut s) = (
        FrameCdfSubset::from_defaults().tile_copy(),
        symbol_decoder(&flag0, TILE_OFFSET, CdfUpdateMode::Enabled),
    );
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
    assert!(
        compound_needs_interp_filter(1, 4, CM::GlobalGlobal, false)
            && !compound_needs_interp_filter(2, 2, CM::GlobalGlobal, false)
    );

    let (mode_ctx, nctx) = compound_motion_contexts();
    assert!(
        mode_ctx.warp_sample_found
            && mode_ctx.warp_sample_found1
            && !decode_local_warp_flag(&nctx, false)
    );

    let (grid_lw, mut blk_lw) = compound_grid_with_warp(mv(24, -8), mv(-16, 40), [None, None]);
    blk_lw.ref_frame1 = None;
    let models_both =
        compound_local_warp_models(&grid_lw, &blk_lw, 1, mv(24, -8), mv(-16, 40)).unwrap();
    assert!(models_both[0].is_some() && models_both[1].is_some());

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
        mv(24, -8),
        false,
        0,
        false,
        BlockPrecisionRecord::default(),
    );
    let models = compound_local_warp_models(
        &g_single,
        &mv_block_at_col2(),
        1,
        mv(24, -8),
        MotionVector::ZERO,
    )
    .unwrap();
    assert!(models[0].is_some() && models[1].is_none());

    let avg = Blend::average_with_implicit_mask(true);
    for (b, mode, exp) in [
        (
            avg,
            CM::GlobalGlobal,
            Blend::Average {
                implicit_mask: false,
                cwp_weight: mc::CWP_EQUAL,
            },
        ),
        (avg, CM::NearNear, avg),
        (
            avg.average_with_cwp_weight(12),
            CM::GlobalGlobal,
            Blend::average_with_implicit_mask(false).average_with_cwp_weight(12),
        ),
    ] {
        assert_eq!(compound_warp_blend(b, false, mode), exp);
    }
    assert!(!compound_local_warp_signal_allowed(
        compound_syntax(CM::NewNew, true),
        2,
        2,
        false,
        REFINE_SWITCHABLE,
        true,
        || [true; 2]
    ));

    for (d, exp) in [(1, mv(48, -24)), (-1, mv(-48, 24))] {
        assert_eq!(project_joint_mvd(mv(96, -48), d, 2), exp);
    }
    for (scale, both, exp) in [
        (1, true, mv(20, 12)),
        (2, false, mv(10, 12)),
        (4, false, mv(10, 3)),
    ] {
        assert_eq!(scale_joint_projected_mvd(mv(10, 6), scale, both), exp);
    }
    for (mode, jmvd, exp) in [
        (CM::NearNear, 4, true),
        (CM::JointNew, 0, true),
        (CM::JointNew, 1, false),
        (CM::NearNew, 0, false),
    ] {
        assert_eq!(compound_cwp_mode_allowed(mode, jmvd), exp);
    }
    assert!(!compound_cwp_signal_allowed(
        true,
        cwp_input(true, false, true)
    ));

    for (mode, opfl, refine, exp) in [
        (CM::NearNear, false, REFINE_SWITCHABLE, false),
        (CM::NearNew, false, REFINE_SWITCHABLE, true),
        (CM::JointNew, true, REFINE_SWITCHABLE, false),
        (CM::JointNew, true, REFINE_ALL, true),
    ] {
        assert_eq!(
            compound_refinemv_is_switchable(compound_syntax(mode, opfl), refine),
            exp
        );
    }
    for (mode, opfl, refine, exp) in [
        (CM::NearNew, false, REFINE_SWITCHABLE, false),
        (CM::NearNew, true, REFINE_SWITCHABLE, true),
        (CM::GlobalGlobal, false, REFINE_ALL, false),
    ] {
        assert_eq!(
            compound_refinemv_mode_allowed(compound_syntax(mode, opfl), refine),
            exp
        );
    }

    for (on, blend, exp) in [
        (true, Blend::default(), true),
        (
            true,
            Blend::Wedge {
                index: 0,
                sign: false,
            },
            false,
        ),
        (true, Blend::DiffWeighted { inverse: false }, false),
        (false, Blend::default(), false),
    ] {
        assert_eq!(compound_refinemv_active_after_blend(on, blend), exp);
    }

    assert_eq!(
        (nctx.use_local_warp_ctx(), nctx.use_extend_warp_ctx()),
        (0, 0)
    );
    let (g_w, b0) = compound_grid_with_warp(
        MotionVector::ZERO,
        MotionVector::ZERO,
        [
            Some([320, -640, 65_536 + 256, -128, 192, 65_536 - 320]),
            Some([-960, 480, 65_536 - 512, 96, -64, 65_536 + 448]),
        ],
    );
    let wctx = block_neighbour_ctx(&g_w, &b0);
    assert!(wctx.use_local_warp_ctx() > 0 && wctx.use_extend_warp_ctx() > 0);

    for (ctx, mode, opfl, enabled) in [
        (8, CM::NearNew, true, false),
        (8, CM::NearNew, true, true),
        (10, CM::NewNew, true, true),
        (6, CM::JointNew, false, false),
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

    let (reference, mv0, mv1) = (
        InterReferenceState::<u8>::empty().unwrap(),
        mv(8, -16),
        mv(-24, 40),
    );
    let records = |w, h, compound_blend, warp_params| {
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
                compound_blend,
                optflow_distances: None,
                residual: None,
            },
        };
        let mut recs = Vec::new();
        crate::test_support::with_auto_backend!(backend => append_compound_temporal_motion(backend, &mut recs, &reference, &[0, 1], &placed, None, 64, 64, 9)).unwrap();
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
    assert_eq!(records(16, 24, Blend::default(), [None, None]), [whole]);
    let warp = Some([1 << 16, 0, 2 << 16, 0, 1 << 16, -(1 << 16)]);
    for (w, h, blend, wp, len) in [
        (16, 24, Blend::default(), [warp, None], 6),
        (16, 24, Blend::default(), [None, warp], 6),
        (
            16,
            16,
            Blend::Wedge {
                index: 0,
                sign: false,
            },
            [None, None],
            4,
        ),
    ] {
        assert_eq!(records(w, h, blend, wp).len(), len);
    }
}

#[test]
fn wedge_dominant_lists_match_the_sample_count() {
    let (sides, mut seen) = ([8, 16, 32, 64], [0usize; 3]);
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
                let got = crate::test_support::with_auto_backend!(backend => wedge_dominant_lists(backend, width, height, (index, sign), x, y)).unwrap();
                assert_eq!(got, want, "{width}x{height} {index} {sign} {x},{y}");
                seen[usize::from(got[0]) + 2 * usize::from(got[1]) - 1] += 1;
            }
        }
    }
    assert!(seen.iter().all(|&c| c > 0));
    assert!(crate::test_support::with_auto_backend!(backend => wedge_dominant_lists(backend, 8, 8, (0, false), 8, 0)).is_err());
}
