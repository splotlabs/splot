// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::reference::buffer::RefSlots;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoderConfig};
use splot_core::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};

use super::*;
use crate::bitstream::tile_payload::FrameCdfSubset;
use crate::prediction::inter::compound::CompoundBlockSyntax;

const TILE_OFFSET: ByteOffset = ByteOffset::new(0);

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

#[test]
fn refinemv_deblock_subpu_geometry_preserves_rectangular_blocks() {
    use crate::filters::deblock::DeblockSubPuSize;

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
    use crate::filters::deblock::DeblockSubPuSize;

    assert_eq!(
        compound_deblock_sub_pu_size(true, true, 8, 16),
        Some(DeblockSubPuSize::square(8))
    );
}

fn encode_wedge_compound_blend() -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    );
    tile.with_row_mut(TileCdfSelector::CompGroupIdx { ctx: 0 }, |row| {
        encoder.write_symbol_u16(row, Symbol::new(1))
    })
    .unwrap()
    .unwrap();
    tile.with_row_mut(TileCdfSelector::CompoundType, |row| {
        encoder.write_symbol_u16(row, Symbol::new(0))
    })
    .unwrap()
    .unwrap();
    tile.with_row_mut(TileCdfSelector::WedgeQuad, |row| {
        encoder.write_symbol_u16(row, Symbol::new(0))
    })
    .unwrap()
    .unwrap();
    tile.with_row_mut(TileCdfSelector::WedgeAngle { quad: 0 }, |row| {
        encoder.write_symbol_u16(row, Symbol::new(0))
    })
    .unwrap()
    .unwrap();
    tile.with_row_mut(TileCdfSelector::WedgeDist2, |row| {
        encoder.write_symbol_u16(row, Symbol::new(0))
    })
    .unwrap()
    .unwrap();
    encoder.write_bool(true).unwrap();
    encoder.finish().unwrap().into_bytes()
}

fn symbol_decoder(payload: &[u8]) -> SymbolDecoder<'_> {
    SymbolDecoder::with_base_and_config(
        payload,
        TILE_OFFSET,
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    )
    .unwrap()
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
fn compound_ref_distance_signs_cover_every_valid_reference_count() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([9, 11, 10, 10, 10, 10, 10]).unwrap();
    let ref_frame_idx = [0, 1, 2, 3, 4, 5, 6];
    let expected = [true, false, true, true, true, true, true];

    for count in 0..=7 {
        let signs = facts(&reference, &ref_frame_idx, 10, count)
            .distance_signs()
            .unwrap();
        assert_eq!(signs[..count], expected[..count]);
        assert_eq!(signs[count..], [true; 7][count..]);
    }
}

fn order_hints(hints: &[u32]) -> InterReferenceState<u8> {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked(hints.iter().copied()).unwrap();
    reference
}

#[test]
fn joint_context_uses_the_selected_ranked_pair() {
    let reference = order_hints(&[9, 10, 11]);
    let ranked = facts(&reference, &[2, 0, 1], 10, 3);
    assert_eq!(
        ranked.is_joint_context((0, 1)).unwrap(),
        0,
        "equal distances"
    );
    assert_eq!(
        ranked.is_joint_context((1, 2)).unwrap(),
        1,
        "unequal distances"
    );
    let restricted = order_hints(&[u32::MAX, 0]);
    assert_eq!(
        facts(&restricted, &[0, 1], 127, 2)
            .is_joint_context((0, 1))
            .unwrap(),
        1,
        "raw restricted order hints keep the restricted-reference term"
    );
}

#[test]
fn joint_context_keeps_reference_bounds_fail_closed() {
    let reference = order_hints(&[9, 11]);
    assert!(matches!(
        facts(&reference, &[0, 1], 10, 2).is_joint_context((2, 0)),
        Err(crate::error::DecodeError::ReferenceState { source })
            if matches!(
                *source,
                crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                    index: 2,
                    list_len: 2,
                }
            )
    ));
    assert!(matches!(
        facts(&reference, &[2], 10, 1).is_joint_context((0, 0)),
        Err(crate::error::DecodeError::ReferenceState { source })
            if matches!(
                *source,
                crate::DecodeReferenceStateError::SlotOutOfRange {
                    slot: 2,
                    slot_count: 2,
                }
            )
    ));
}

#[test]
fn backward_references_preserve_wide_order_hints() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint =
        RefSlots::from_iter_checked([0x7fff_fffe, 0x8000_0002, u32::MAX]).unwrap();

    let backward = facts(&reference, &[0, 1, 2], 0x8000_0000, 3).backward()[..4].to_vec();
    assert_eq!(backward, [false, true, false, false]);
}

#[test]
fn compound_ref_distance_signs_preserve_wide_order_hints() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint =
        RefSlots::from_iter_checked([0x7fff_fffe, 0x8000_0002, u32::MAX]).unwrap();

    assert_eq!(
        facts(&reference, &[0, 1, 2], 0x8000_0000, 3)
            .distance_signs()
            .unwrap(),
        [true, false, true, true, true, true, true]
    );
}

#[test]
fn compound_ref_distance_signs_keep_invalid_reference_map_fail_closed() {
    let reference = InterReferenceState::<u8>::empty().unwrap();
    let error = facts(&reference, &[], 10, 1).distance_signs().unwrap_err();
    assert!(matches!(
        error,
        crate::error::DecodeError::HeaderState { source }
            if matches!(*source, crate::DecodeHeaderStateError::InvalidInterReferenceMap)
    ));
}

#[test]
fn compound_ref_distance_signs_keep_missing_order_hint_fail_closed() {
    let reference = InterReferenceState::<u8>::empty().unwrap();
    let error = facts(&reference, &[0], 10, 1).distance_signs().unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::SlotOutOfRange {
                    slot: 0,
                    slot_count: 0,
                }
            )
    ));
}

#[test]
fn compound_reference_tools_keep_missing_frame_size_typed() {
    let fixture = include_bytes!(
        "../../../../../../../tests/conformance/vectors/valid/syn-2frame-inter-64x64.ivf"
    );
    let (_, mut core, _) =
        crate::prediction::inter::tests::parse_inter_core_for_validation(fixture).unwrap();
    let compound = crate::prediction::inter::compound::CompoundBlockSyntax {
        y_mode: CompoundMode::NearNear,
        use_optflow: false,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    };
    let reference = InterReferenceState::<u8>::empty().unwrap();
    core.frame_size = None;
    let error = FrameRefFacts::new(&core, &reference, &[], 0)
        .sized_pair(compound.ref_frame0, compound.ref_frame1)
        .unwrap_err();
    assert!(matches!(
        error,
        crate::error::DecodeError::HeaderState { source }
            if matches!(*source, crate::DecodeHeaderStateError::MissingFrameSize)
    ));

    core.frame_type = Some(FrameType::Switch);
    assert_eq!(
        FrameRefFacts::new(&core, &reference, &[], 0)
            .sized_pair(compound.ref_frame0, compound.ref_frame1)
            .unwrap(),
        None
    );
}

#[test]
fn compound_reference_order_hint_covers_every_valid_reference_index() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([9, 11, 13, 15, 17, 19, 21]).unwrap();
    let ref_frame_idx = [0, 1, 2, 3, 4, 5, 6];

    for (ref_frame, expected) in reference.ref_order_hint.iter().copied().enumerate() {
        assert_eq!(
            facts(&reference, &ref_frame_idx, 0, 0)
                .hint(ref_frame as i8)
                .unwrap(),
            CompoundOrderHint::Value(i64::from(expected))
        );
    }
}

#[test]
fn compound_reference_order_hint_keeps_reference_list_bounds_fail_closed() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([9]).unwrap();
    let error = facts(&reference, &[0], 0, 0).hint(1).unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                    index: 1,
                    list_len: 1,
                }
            )
    ));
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
                    && issue.message()
                        == format!(
                            "reference-list index {invalid} is outside the active 1-entry reference map"
                        )
        ));
    }
}

#[test]
fn compound_reference_order_hint_keeps_negative_reference_index_fail_closed() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([9]).unwrap();
    let error = facts(&reference, &[0], 0, 0).hint(-1).unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                    index: -1,
                    list_len: 1,
                }
            )
    ));
}

#[test]
fn compound_reference_order_hint_keeps_slot_conversion_and_bounds_fail_closed() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([9]).unwrap();
    let error = facts(&reference, &[u32::MAX], 0, 0).hint(0).unwrap_err();
    let expected_slot = usize::try_from(u32::MAX).unwrap_or(usize::MAX);

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::SlotOutOfRange {
                    slot,
                    slot_count: 1,
                } if slot == expected_slot
            )
    ));
}

#[test]
fn compound_reference_facts_keep_reference_list_bounds_fail_closed() {
    let reference = InterReferenceState::<u8>::empty().unwrap();
    let error = reference_size(&reference, &[], 0).unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                    index: 0,
                    list_len: 0,
                }
            )
    ));
}

#[test]
fn compound_reference_facts_keep_negative_reference_index_fail_closed() {
    let reference = InterReferenceState::<u8>::empty().unwrap();
    let error = reference_size(&reference, &[0], -1).unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                    index: -1,
                    list_len: 1,
                }
            )
    ));
}

#[test]
fn compound_reference_facts_keep_slot_conversion_and_bounds_fail_closed() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint.push(9);
    let error = reference_size(&reference, &[u32::MAX], 0).unwrap_err();
    let expected_slot = usize::try_from(u32::MAX).unwrap_or(usize::MAX);

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::SlotOutOfRange {
                    slot,
                    slot_count: 1,
                } if slot == expected_slot
            )
    ));
}

#[test]
fn compound_reference_facts_keep_missing_order_hint_fail_closed() {
    let reference = InterReferenceState::<u8>::empty().unwrap();
    let error = reference_size(&reference, &[0], 0).unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::SlotOutOfRange {
                    slot: 0,
                    slot_count: 0,
                }
            )
    ));
}

#[test]
fn compound_reference_facts_keep_missing_width_fail_closed() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint.push(9);
    let error = reference_size(&reference, &[0], 0).unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::SlotOutOfRange {
                    slot: 0,
                    slot_count: 0,
                }
            )
    ));
}

#[test]
fn compound_reference_facts_keep_missing_height_fail_closed() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint.push(9);
    reference.ref_frame_width.push(64);
    let error = reference_size(&reference, &[0], 0).unwrap_err();

    assert!(matches!(
        error,
        crate::error::DecodeError::ReferenceState { source }
            if matches!(
                *source,
                crate::DecodeReferenceStateError::SlotOutOfRange {
                    slot: 0,
                    slot_count: 0,
                }
            )
    ));
}

#[test]
fn compound_reference_facts_map_the_full_order_hint_domain() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint =
        RefSlots::from_iter_checked([u32::MAX, i32::MAX as u32 + 1]).unwrap();
    reference.ref_frame_width = RefSlots::from_iter_checked([64, 64]).unwrap();
    reference.ref_frame_height = RefSlots::from_iter_checked([64, 64]).unwrap();

    assert_eq!(
        reference_size(&reference, &[0, 1], 0).unwrap().0,
        CompoundOrderHint::Restricted
    );
    assert_eq!(
        reference_size(&reference, &[0, 1], 1).unwrap().0,
        CompoundOrderHint::Value(i64::from(i32::MAX) + 1)
    );
}

#[test]
fn compound_sized_reference_facts_reject_restricted_references() {
    let fixture = include_bytes!(
        "../../../../../../../tests/conformance/vectors/valid/syn-2frame-inter-64x64.ivf"
    );
    let (_, core, _) =
        crate::prediction::inter::tests::parse_inter_core_for_validation(fixture).unwrap();
    let frame_size = core.frame_size.unwrap();
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([0, 0]).unwrap();
    reference.ref_frame_width = RefSlots::from_iter_checked([frame_size.width; 2]).unwrap();
    reference.ref_frame_height = RefSlots::from_iter_checked([frame_size.height; 2]).unwrap();
    let compound = crate::prediction::inter::compound::CompoundBlockSyntax {
        y_mode: CompoundMode::NearNear,
        use_optflow: false,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    };

    assert!(
        FrameRefFacts::new(&core, &reference, &[0, 1], 2)
            .sized_pair(compound.ref_frame0, compound.ref_frame1)
            .unwrap()
            .is_some()
    );
    reference.ref_order_hint[0] = u32::MAX;
    assert_eq!(
        FrameRefFacts::new(&core, &reference, &[0, 1], 2)
            .sized_pair(compound.ref_frame0, compound.ref_frame1)
            .unwrap(),
        None
    );
}

#[test]
fn compound_reference_order_hint_maps_the_full_relative_distance_domain() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint =
        RefSlots::from_iter_checked([u32::MAX, i32::MAX as u32 + 1]).unwrap();

    assert_eq!(
        facts(&reference, &[0, 1], 0, 0).hint(0).unwrap(),
        CompoundOrderHint::Restricted
    );
    assert_eq!(
        facts(&reference, &[0, 1], 0, 0).hint(1).unwrap(),
        CompoundOrderHint::Value(i64::from(i32::MAX) + 1)
    );
    assert_eq!(
        CompoundOrderHint::Value(i64::from(i32::MAX) + 1)
            .relative_dist(CompoundOrderHint::current(i32::MAX as u32)),
        1
    );
}

#[test]
fn compound_current_order_hint_preserves_the_full_domain() {
    let fixture = include_bytes!(
        "../../../../../../../tests/conformance/vectors/valid/syn-2frame-inter-64x64.ivf"
    );
    let (_, mut core, _) =
        crate::prediction::inter::tests::parse_inter_core_for_validation(fixture).unwrap();
    core.order_hint = Some(u32::MAX);

    assert_eq!(
        FrameRefFacts::new(&core, &InterReferenceState::<u8>::empty().unwrap(), &[], 0).current,
        CompoundOrderHint::Value(i64::from(u32::MAX))
    );
}

#[test]
fn compound_furthest_future_ref_excludes_restricted_references() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([u32::MAX, 15]).unwrap();

    assert_eq!(
        facts(&reference, &[0, 1], 10, 2)
            .furthest_future_ref()
            .unwrap(),
        Some(1)
    );
}

#[test]
fn compound_furthest_future_ref_ranks_by_raw_order_hint() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint =
        RefSlots::from_iter_checked([i32::MAX as u32 + 128, i32::MAX as u32 + 129]).unwrap();

    assert_eq!(
        facts(&reference, &[0, 1], i32::MAX as u32, 2)
            .furthest_future_ref()
            .unwrap(),
        Some(1)
    );
}

#[test]
fn compound_joint_projection_preserves_restricted_reference_semantics() {
    let current = CompoundOrderHint::current(10);
    let ordinary = CompoundOrderHint::Value(200);
    let restricted = CompoundOrderHint::Restricted;
    let projection = compound_joint_mv_projection_from_order_hints(current, ordinary, restricted);

    assert_eq!(projection.base_list, 1);
    assert_eq!(projection.first_dist, 127);
    assert_eq!(projection.second_dist, -127);
    assert!(compound_references_same_side(
        current,
        restricted,
        CompoundOrderHint::Value(0),
    ));
}

fn encode_compound_flag(selector: TileCdfSelector, enabled: bool) -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    );
    tile.with_row_mut(selector, |row| {
        encoder.write_symbol_u16(row, Symbol::new(u8::from(enabled)))
    })
    .unwrap()
    .unwrap();
    encoder.finish().unwrap().into_bytes()
}

#[test]
fn compound_blend_reads_wedge_index_and_sign() {
    let payload = encode_wedge_compound_blend();
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&payload);

    let blend = read_compound_blend_syntax(
        &mut tile,
        &mut symbols,
        CompoundBlendToolConfig {
            masked_enabled: true,
            implicit_mask: false,
        },
        CompoundBlendInput {
            use_optflow: false,
            joint_amvd: false,
            switchable_refinemv_on: false,
            n4w: 2,
            n4h: 2,
            block_size_index: 3,
            comp_group_idx_ctx: 0,
        },
        TILE_OFFSET,
    )
    .unwrap();

    assert_eq!(
        blend,
        mc::CompoundBlend::Wedge {
            index: 0,
            sign: true,
        }
    );
}

#[test]
fn compound_refinement_forces_average_without_blend_symbols() {
    for (use_optflow, joint_amvd, switchable_refinemv_on) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let payload = encode_wedge_compound_blend();
        let mut tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut symbols = symbol_decoder(&payload);
        let before = symbols.checkpoint();

        let blend = read_compound_blend_syntax(
            &mut tile,
            &mut symbols,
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

        assert_eq!(blend, mc::CompoundBlend::average_with_implicit_mask(true));
        assert_eq!(symbols.checkpoint(), before);
    }
}

#[test]
fn compound_optflow_forces_sharp_interp_without_symbols() {
    let payload = encode_compound_flag(TileCdfSelector::UseLocalWarp { ctx: 0 }, false);
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&payload);
    let before = symbols.checkpoint();

    let interp = resolve_compound_interp_filter(
        &mut tile,
        &mut symbols,
        FrameInterpolationFilter::Switchable,
        true,
        true,
        0,
    )
    .unwrap();

    assert_eq!(interp, ReconInterpolationFilter::EightTapSharp);
    assert_eq!(symbols.checkpoint(), before);
}

#[test]
fn narrow_global_compound_block_needs_interp_filter() {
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
}

#[test]
fn compound_simple_motion_consumes_local_warp_gate() {
    let (mode_ctx, neighbour_ctx) = compound_motion_contexts();
    assert!(mode_ctx.warp_sample_found && mode_ctx.warp_sample_found1);
    let ctx = neighbour_ctx.use_local_warp_ctx();
    let payload = encode_compound_flag(TileCdfSelector::UseLocalWarp { ctx }, false);
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&payload);

    let local_warp =
        read_compound_motion_mode_syntax(&mut tile, &mut symbols, true, &neighbour_ctx);

    assert!(!local_warp);
    symbols.exit_symbol().unwrap();
}

#[test]
fn compound_local_warp_symbol_reports_localwarp_when_set() {
    let (_, neighbour_ctx) = compound_motion_contexts();
    let ctx = neighbour_ctx.use_local_warp_ctx();
    let payload = encode_compound_flag(TileCdfSelector::UseLocalWarp { ctx }, true);
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&payload);

    let local_warp =
        read_compound_motion_mode_syntax(&mut tile, &mut symbols, true, &neighbour_ctx);

    assert!(local_warp);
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

    assert!(models[0].is_some(), "list-0 warp model");
    assert!(models[1].is_some(), "list-1 warp model");
}

#[test]
fn compound_local_warp_uses_translation_for_a_list_without_samples() {
    let mut grid = NeighbourMvGrid::new(16, 16).unwrap();
    grid.record_block(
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
    let models = compound_local_warp_models(
        &grid,
        &block,
        1,
        MotionVector { row: 24, col: -8 },
        MotionVector::ZERO,
    )
    .unwrap();

    assert!(models[0].is_some(), "list-0 warp model");
    assert_eq!(models[1], None, "list-1 translational fallback");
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

/// § 7.13.3.14: the implicit-mask average excludes `GLOBAL_GLOBALMV`, with
/// or without a global warp, and keeps its `cwp_idx` weight.
#[test]
fn global_globalmv_average_drops_the_implicit_mask() {
    let average = mc::CompoundBlend::average_with_implicit_mask(true);
    assert_eq!(
        compound_warp_blend(average, false, CompoundMode::GlobalGlobal),
        mc::CompoundBlend::Average {
            implicit_mask: false,
            cwp_weight: mc::CWP_EQUAL,
        }
    );
    assert_eq!(
        compound_warp_blend(average, false, CompoundMode::NearNear),
        average
    );
    let weighted = average.average_with_cwp_weight(12);
    assert_eq!(
        compound_warp_blend(weighted, false, CompoundMode::GlobalGlobal),
        mc::CompoundBlend::average_with_implicit_mask(false).average_with_cwp_weight(12)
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
fn compound_optflow_suppresses_local_warp_gate() {
    let compound = super::super::super::compound::CompoundBlockSyntax {
        y_mode: CompoundMode::NewNew,
        use_optflow: true,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    };

    assert!(!compound_local_warp_signal_allowed(
        compound,
        2,
        2,
        false,
        REFINE_SWITCHABLE,
        true,
        || [true; 2],
    ));
}

#[test]
fn joint_mvd_projection_uses_reference_distance_ratio() {
    assert_eq!(
        project_joint_mvd(MotionVector { row: 96, col: -48 }, 1, 2),
        MotionVector { row: 48, col: -24 }
    );
    assert_eq!(
        project_joint_mvd(MotionVector { row: 96, col: -48 }, -1, 2),
        MotionVector { row: -48, col: 24 }
    );
}

#[test]
fn joint_mvd_scale_mode_matches_amvd_and_non_amvd_axes() {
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
}

#[test]
fn compound_cwp_mode_allows_unscaled_joint_newmv() {
    assert!(compound_cwp_mode_allowed(CompoundMode::NearNear, 4));
    assert!(compound_cwp_mode_allowed(CompoundMode::JointNew, 0));
    assert!(!compound_cwp_mode_allowed(CompoundMode::JointNew, 1));
    assert!(!compound_cwp_mode_allowed(CompoundMode::NearNew, 0));
}

#[test]
fn compound_optflow_suppresses_cwp_symbols() {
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
    let mut compound = crate::prediction::inter::compound::CompoundBlockSyntax {
        y_mode: CompoundMode::NearNear,
        use_optflow: false,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    };

    assert!(compound_all_opfl_block_allowed(compound, 2, 2, equal));
    assert!(!compound_all_opfl_block_allowed(compound, 1, 2, equal));
    assert!(!compound_all_opfl_block_allowed(compound, 2, 2, unequal));
    assert!(!compound_all_opfl_block_allowed(compound, 2, 2, masked));
    compound.y_mode = CompoundMode::GlobalGlobal;
    assert!(!compound_all_opfl_block_allowed(compound, 2, 2, equal));
}

#[test]
fn compound_refinemv_switchability_matches_mode_and_optflow() {
    let mut compound = crate::prediction::inter::compound::CompoundBlockSyntax {
        y_mode: CompoundMode::NearNear,
        use_optflow: false,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    };
    assert!(!compound_refinemv_is_switchable(
        compound,
        REFINE_SWITCHABLE
    ));
    compound.y_mode = CompoundMode::NearNew;
    assert!(compound_refinemv_is_switchable(compound, REFINE_SWITCHABLE));
    assert!(!compound_refinemv_mode_allowed(compound, REFINE_SWITCHABLE));
    compound.use_optflow = true;
    assert!(compound_refinemv_mode_allowed(compound, REFINE_SWITCHABLE));
    compound.y_mode = CompoundMode::JointNew;
    assert!(!compound_refinemv_is_switchable(
        compound,
        REFINE_SWITCHABLE
    ));
    assert!(compound_refinemv_is_switchable(compound, REFINE_ALL));
    compound.y_mode = CompoundMode::GlobalGlobal;
    compound.use_optflow = false;
    assert!(!compound_refinemv_mode_allowed(compound, REFINE_ALL));
}

#[test]
fn compound_masked_blends_cancel_default_refinemv() {
    for (blend, expected) in [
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
        assert_eq!(compound_refinemv_active_after_blend(true, blend), expected);
    }
    assert!(!compound_refinemv_active_after_blend(
        false,
        mc::CompoundBlend::default()
    ));
}

#[test]
fn wedge_temporal_storage_keeps_only_a_dominant_reference() {
    let blend = mc::CompoundBlend::Wedge {
        index: 0,
        sign: false,
    };
    assert_eq!(
        crate::test_support::with_auto_backend!(backend => {
            wedge_temporal_allowed_lists(backend, blend, 64, 64, 0, 0)
        })
        .unwrap(),
        [false, true]
    );
    assert_eq!(
        crate::test_support::with_auto_backend!(backend => {
            wedge_temporal_allowed_lists(backend, blend, 64, 64, 56, 0)
        })
        .unwrap(),
        [true, false]
    );
    assert_eq!(
        crate::test_support::with_auto_backend!(backend => {
            wedge_temporal_allowed_lists(backend, blend, 64, 64, 32, 24)
        })
        .unwrap(),
        [true; 2]
    );
}

#[test]
fn compound_opfl_near_near_uses_one_paired_drl_idx() {
    let mut compound = crate::prediction::inter::compound::CompoundBlockSyntax {
        y_mode: CompoundMode::NearNear,
        use_optflow: false,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    };

    assert!(compound_reads_second_drl(compound));
    compound.use_optflow = true;
    assert!(!compound_reads_second_drl(compound));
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
    let stack = crate::prediction::inter::find_mv_stack::CompoundMvStack::from_candidates(
        pairs
            .map(
                |mvs| crate::prediction::inter::find_mv_stack::CompoundMvCandidate {
                    mvs,
                    cwp_weight: mc::CWP_EQUAL,
                },
            )
            .to_vec(),
    );
    assert_eq!(stack.candidate(0).mvs, pairs[0]);
    assert_eq!(stack.candidate(1).mvs, pairs[1]);

    let compound = crate::prediction::inter::compound::CompoundBlockSyntax {
        y_mode: CompoundMode::NearNear,
        use_optflow: true,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    };
    let independent_called = core::cell::Cell::new(false);
    let selected = select_near_near_candidates(
        compound_reads_second_drl(compound).then_some([0, 0]),
        1,
        |idx| stack.candidate(idx).mvs,
        |_| {
            independent_called.set(true);
            pairs[0]
        },
    );
    assert_eq!(selected, pairs[1]);
    assert!(!independent_called.get());
}

#[test]
fn skip_mode_default_pair_treats_restricted_order_hint_as_zero_distance() {
    assert_eq!(
        skip_mode_default_pair(
            CompoundOrderHint::current(0),
            Some((CompoundOrderHint::Restricted, CompoundOrderHint::Value(1),)),
        ),
        (0, 1)
    );
    assert_eq!(
        skip_mode_default_pair(CompoundOrderHint::current(0), None),
        (0, 0)
    );
}

#[test]
fn compound_local_warp_neighbour_raises_warp_contexts() {
    let (grid, block) = compound_motion_grid_and_block(MotionVector::ZERO, MotionVector::ZERO);
    let baseline = block_neighbour_ctx(&grid, &block);
    assert_eq!(baseline.use_local_warp_ctx(), 0);
    assert_eq!(baseline.use_extend_warp_ctx(), 0);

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
    let warp_ctx = block_neighbour_ctx(&grid, &block);
    assert!(warp_ctx.use_local_warp_ctx() > 0);
    assert!(warp_ctx.use_extend_warp_ctx() > 0);
}

#[test]
fn switchable_refinemv_reads_both_values_at_the_optflow_context() {
    for enabled in [false, true] {
        let payload = encode_compound_flag(TileCdfSelector::UseRefinemv { ctx: 8 }, enabled);
        let mut tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut symbols = symbol_decoder(&payload);

        let use_refinemv =
            read_compound_use_refinemv_syntax(&mut tile, &mut symbols, CompoundMode::NearNew, true);

        assert_eq!(use_refinemv, enabled);
        symbols.exit_symbol().unwrap();
    }
}

#[test]
fn switchable_refinemv_context_drops_one_past_global_for_optflow() {
    let payload = encode_compound_flag(TileCdfSelector::UseRefinemv { ctx: 10 }, true);
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&payload);

    let use_refinemv =
        read_compound_use_refinemv_syntax(&mut tile, &mut symbols, CompoundMode::NewNew, true);

    assert!(use_refinemv);
    symbols.exit_symbol().unwrap();

    let payload = encode_compound_flag(TileCdfSelector::UseRefinemv { ctx: 6 }, false);
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut symbols = symbol_decoder(&payload);

    let use_refinemv =
        read_compound_use_refinemv_syntax(&mut tile, &mut symbols, CompoundMode::JointNew, false);

    assert!(!use_refinemv);
    symbols.exit_symbol().unwrap();
}

#[test]
fn compound_temporal_motion_merges_records_only_for_uniform_blocks() {
    let reference = InterReferenceState::<u8>::empty().unwrap();
    let compound = CompoundBlockSyntax {
        y_mode: CompoundMode::NewNew,
        use_optflow: false,
        ref_frame0: 0,
        ref_frame1: 1,
        mv0: MotionVector { row: 8, col: -16 },
        mv1: MotionVector { row: -24, col: 40 },
    };
    let records = |width, height, blend, warp_params| {
        let placed = PlacedInterBlock {
            luma: [16, 24, width, height].map(|v| v as u32),
            chroma_luma: [16, 24, width, height].map(|v| v as u32),
            predict_chroma: false,
            sub8x8_chroma: false,
            interintra_chroma: false,
            interintra_edges: [crate::pipeline::reconstruct::IntraEdgeAvailability::new(true, true);
                2],
            block: InterBlock {
                ref_frame0: 0,
                ref_frame1: Some(1),
                mv: compound.mv0,
                mv1: compound.mv1,
                interp: ReconInterpolationFilter::EightTap,
                warp_params,
                bawp: BawpSyntax::default(),
                interintra: None,
                compound_blend: blend,
                optflow_distances: None,
                residual: None,
            },
        };
        let mut records = Vec::new();
        crate::test_support::with_auto_backend!(backend => {
            append_compound_temporal_motion(
                backend,
                &mut records,
                &reference,
                &[0, 1],
                &placed,
                None,
                64,
                64,
                9,
            )
        })
        .unwrap();
        records
    };
    let average = mc::CompoundBlend::default();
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
        compound.mv0,
        compound.mv1,
        [None, None],
    );
    assert_eq!(records(16, 24, average, [None, None]), [whole]);
    let warp = Some([1 << 16, 0, 2 << 16, 0, 1 << 16, -(1 << 16)]);
    assert_eq!(records(16, 24, average, [warp, None]).len(), 6);
    assert_eq!(records(16, 24, average, [None, warp]).len(), 6);
    let wedge = mc::CompoundBlend::Wedge {
        index: 0,
        sign: false,
    };
    assert_eq!(records(16, 16, wedge, [None, None]).len(), 4);
}

/// Every 8x8 unit of every wedge block size, index and sign: the lane
/// counts pick the lists the per-sample count of the mask rows picks.
#[test]
fn wedge_dominant_lists_match_the_sample_count() {
    let sides = [8, 16, 32, 64];
    let mut seen = [0usize; 3];
    for (width, height) in sides.into_iter().flat_map(|w| sides.map(|h| (w, h))) {
        for (index, sign) in (0..68u8).flat_map(|index| [(index, false), (index, true)]) {
            for (x, y) in (0..height)
                .step_by(8)
                .flat_map(|y| (0..width).step_by(8).map(move |x| (x, y)))
            {
                let mut dominant = [0usize; 2];
                let rows = splot_recon::wedge_mask_rows(width, height, usize::from(index), sign);
                for row in rows.unwrap().skip(y).take(8) {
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
    assert!(seen.iter().all(|&count| count > 0), "{seen:?}");
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            wedge_dominant_lists(backend, 8, 8, (0, false), 8, 0)
        })
        .is_err()
    );
}

#[test]
fn furthest_future_ref_ignores_entries_past_num_total_refs() {
    let mut reference = InterReferenceState::<u8>::empty().unwrap();
    reference.ref_order_hint = RefSlots::from_iter_checked([8, 15, 99]).unwrap();
    assert_eq!(
        facts(&reference, &[0, 1, 2], 10, 2)
            .furthest_future_ref()
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        facts(&reference, &[0, 1, 2], 10, 3)
            .furthest_future_ref()
            .unwrap(),
        Some(2)
    );
}
