// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Arc;

use super::cdf::{TileCdfError, TileCdfPolicyInput, TileCdfSelector};
use super::*;
use crate::DecodeLimitThreshold;
use splot_core::headers::tile_group::{TileGroupFraming, parse_tile_group_framing};
use splot_core::symbol::{SymbolDecoder, SymbolDecoderConfig};
use splot_core::types::ObuType;

const MAX: fn(u64) -> DecodeLimitThreshold = DecodeLimitThreshold::Max;
fn one_tile_grid() -> TileGridFacts<'static> {
    TileGridFacts::new(1, 1, &[0, 16], &[0, 8])
}

fn base_frame() -> TileFrameFacts {
    TileFrameFacts::new(ObuType::ClosedLoopKey, true, true, 42, false)
}

fn one_tile_framing(payload: &[u8]) -> TileGroupFraming {
    parse_tile_group_framing(payload, 0, 0, 1, false)
}

fn input<'a>(
    payload: &'a [u8],
    framing: &'a TileGroupFraming,
    limits: DecodeLimits,
) -> TilePayloadBoundaryInput<'a, 'a> {
    input_with_frame(payload, framing, base_frame(), limits)
}

fn input_with_frame<'a>(
    payload: &'a [u8],
    framing: &'a TileGroupFraming,
    frame: TileFrameFacts,
    limits: DecodeLimits,
) -> TilePayloadBoundaryInput<'a, 'a> {
    TilePayloadBoundaryInput::new(
        payload,
        ByteOffset::new(256),
        framing,
        one_tile_grid(),
        frame,
        limits,
    )
}

fn input_with_grid<'a>(
    payload: &'a [u8],
    framing: &'a TileGroupFraming,
    grid: TileGridFacts<'a>,
    limits: DecodeLimits,
) -> TilePayloadBoundaryInput<'a, 'a> {
    TilePayloadBoundaryInput::new(
        payload,
        ByteOffset::new(256),
        framing,
        grid,
        base_frame(),
        limits,
    )
}

pub fn unsupported(error: &TilePayloadBoundaryError) -> TilePayloadUnsupported {
    let TilePayloadBoundaryError::Unsupported(unsupported) = error else {
        panic!("expected unsupported tile payload boundary");
    };
    *unsupported
}

fn invalid_grid_tile_num(error: &TilePayloadBoundaryError) -> u32 {
    let TilePayloadBoundaryError::Malformed(TilePayloadMalformed::InvalidTileGrid { tile_num }) =
        error
    else {
        panic!("expected invalid tile grid");
    };
    *tile_num
}

fn limit_error(error: &TilePayloadBoundaryError) -> DecodeLimitError {
    let TilePayloadBoundaryError::Limit(limit) = error else {
        panic!("expected tile payload boundary limit");
    };
    *limit
}

#[test]
fn single_tile_payload_yields_deterministic_work_unit() {
    let payload = [0x80, 0x00];
    let framing = one_tile_framing(&payload);
    let mut plan =
        plan_tile_payload_boundary(&input(&payload, &framing, DecodeLimits::unlimited())).unwrap();

    assert_eq!(plan.work_units().len(), 1);
    let (tile_bytes, unit) = plan.tile_mut(0).unwrap();
    assert_eq!(unit.tile_num(), 0);
    assert_eq!(unit.mi_row_range(), 0..8);
    assert_eq!(unit.mi_col_range(), 0..16);
    assert_eq!(tile_bytes, &payload);
    assert_eq!(
        unit.tile_byte_span(),
        ByteSpan::new(ByteOffset::new(256), 2)
    );
    assert_eq!(unit.tile_size(), 2);
    assert_eq!(unit.cdf().update_mode(), CdfUpdateMode::Enabled);
    assert!(unit.cdf().save_policy().copy_cdf);
    assert!(!unit.cdf().save_policy().avg_cdf);
    let selector = TileCdfSelector::DoSplit {
        plane_start: 0,
        ctx: 0,
    };
    assert_eq!(
        unit.cdf_mut()
            .tile_cdfs_mut()
            .with_row_mut(selector, |row| row.to_vec())
            .unwrap(),
        splot_core::tables::cdf::DEFAULT_DO_SPLIT_CDF[0][0].as_slice()
    );

    let cdf_before = unit
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(selector, |row| row.to_vec())
        .unwrap();
    let mut symbol = SymbolDecoder::with_base_and_config(
        &payload,
        ByteOffset::new(256),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    )
    .unwrap();
    plan.work_units_mut()[0]
        .cdf_mut()
        .tile_cdfs_mut()
        .read_partition_entry_symbol(selector, &mut symbol)
        .unwrap();
    assert_ne!(
        plan.work_units_mut()[0]
            .cdf_mut()
            .tile_cdfs_mut()
            .with_row_mut(selector, |row| row.to_vec())
            .unwrap(),
        cdf_before.as_slice()
    );

    assert!(plan.reaches_last_tile_group());
}

#[test]
fn cdf_update_disable_is_recorded_without_symbol_finish() {
    let payload = [0x80];
    let framing = one_tile_framing(&payload);
    let mut frame = base_frame();
    frame.disable_cdf_update = true;
    let input = input_with_frame(&payload, &framing, frame, DecodeLimits::unlimited());
    let plan = plan_tile_payload_boundary(&input).unwrap();

    assert_eq!(
        plan.work_units()[0].cdf().update_mode(),
        CdfUpdateMode::Disabled
    );
}

#[test]
fn cdf_policy_tile_dimensions_are_derived_from_planned_grid() {
    let payload = [0x80, 0x00];
    let framing = one_tile_framing(&payload);
    let frame = base_frame().with_cdf_policy(TileCdfPolicyInput::new(16, 1, true, true, 0));
    let input = input_with_frame(&payload, &framing, frame, DecodeLimits::unlimited());
    let plan = plan_tile_payload_boundary(&input).unwrap();
    let save_policy = plan.work_units()[0].cdf().save_policy();

    assert_eq!(save_policy.num_log2, 0);
    assert!(save_policy.avg_cdf);
    assert!(!save_policy.copy_cdf);
}

#[test]
fn cdf_context_update_tile_id_is_validated_against_planned_grid() {
    let payload = [0x80, 0x00];
    let framing = one_tile_framing(&payload);
    let frame = base_frame().with_cdf_policy(TileCdfPolicyInput::new(16, 1, false, false, 2));
    let input = input_with_frame(&payload, &framing, frame, DecodeLimits::unlimited());
    let error = plan_tile_payload_boundary(&input).unwrap_err();

    let TilePayloadBoundaryError::Cdf(TileCdfError::ContextUpdateTileOutOfRange {
        context_update_tile_id,
        tile_count,
    }) = error
    else {
        panic!("expected cdf context-update tile error");
    };
    assert_eq!(context_update_tile_id, 2);
    assert_eq!(tile_count, 1);
}

#[test]
fn multiple_tiles_are_retained_as_work_units() {
    let payload = [0x00, 0x80, 0x00];
    let framing = parse_tile_group_framing(&payload, 0, 1, 1, false);
    let grid = TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8]);
    let plan = plan_tile_payload_boundary(&input_with_grid(
        &payload,
        &framing,
        grid,
        DecodeLimits::unlimited(),
    ))
    .unwrap();

    assert_eq!(plan.work_units().len(), 2);
    let first = &plan.work_units()[0];
    assert_eq!(first.tile_num(), 0);
    assert_eq!(first.mi_row_range(), 0..8);
    assert_eq!(first.mi_col_range(), 0..16);
    assert_eq!(plan.resolved_tile_bytes(first).unwrap(), &[0x80]);
    assert_eq!(
        first.tile_byte_span(),
        ByteSpan::new(ByteOffset::new(257), 1)
    );
    assert!(first.cdf().save_policy().copy_cdf);
    let second = &plan.work_units()[1];
    assert_eq!(second.tile_num(), 1);
    assert_eq!(second.mi_row_range(), 0..8);
    assert_eq!(second.mi_col_range(), 16..32);
    assert_eq!(plan.resolved_tile_bytes(second).unwrap(), &[0x00]);
    assert_eq!(
        second.tile_byte_span(),
        ByteSpan::new(ByteOffset::new(258), 1)
    );
    assert!(!second.cdf().save_policy().copy_cdf);
}

#[test]
fn continuation_preserves_distinct_payload_owners_and_offsets() {
    let first_payload = [0x80];
    let second_payload = [0x00];
    let first_framing = parse_tile_group_framing(&first_payload, 0, 0, 1, false);
    let second_framing = parse_tile_group_framing(&second_payload, 1, 1, 1, false);
    let grid = TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8]);
    let first_frame = TileFrameFacts::new(ObuType::ClosedLoopKey, true, false, 42, false);
    let second_frame = TileFrameFacts::new(ObuType::ClosedLoopKey, true, true, 42, false);
    let mut first = plan_tile_payload_boundary(&TilePayloadBoundaryInput::new(
        &first_payload,
        ByteOffset::new(17),
        &first_framing,
        grid,
        first_frame,
        DecodeLimits::unlimited(),
    ))
    .unwrap();
    let second = plan_tile_payload_boundary(&TilePayloadBoundaryInput::new(
        &second_payload,
        ByteOffset::new(901),
        &second_framing,
        grid,
        second_frame,
        DecodeLimits::unlimited(),
    ))
    .unwrap();

    let source = SourceBytes::new(&first_payload, 17);
    assert!(first.uses_only(source));
    assert!(!first.uses_only(SourceBytes::new(&first_payload, 18)));
    first.append_continuation(second, &mut Vec::new()).unwrap();
    assert!(!first.uses_only(source));
    assert_eq!(
        first.resolved_tile_bytes(&first.work_units()[0]),
        Some(&[0x80][..])
    );
    assert_eq!(
        first.resolved_tile_bytes(&first.work_units()[1]),
        Some(&[0x00][..])
    );
    assert_eq!(first.work_units()[0].tile_byte_span().start.get(), 17);
    assert_eq!(first.work_units()[1].tile_byte_span().start.get(), 901);
}

#[test]
fn defaults_follow_the_quantizer_without_mutating_a_live_frame() {
    let mut storage = TileCdfStorage::default();
    let low = Arc::clone(TileCdfStorage::defaults(&mut storage.defaults, 0));
    assert!(Arc::ptr_eq(
        &low,
        TileCdfStorage::defaults(&mut storage.defaults, 90)
    ));
    let high = TileCdfStorage::defaults(&mut storage.defaults, 255);
    assert_eq!(**high, FrameCdfSubset::default_for_base_q(255));
    assert_eq!(*low, FrameCdfSubset::from_defaults());
    let ptr = Arc::as_ptr(high);
    let reset = TileCdfStorage::defaults(&mut storage.defaults, 91);
    assert_eq!(ptr, Arc::as_ptr(reset));
    assert_eq!(**reset, FrameCdfSubset::default_for_base_q(91));
}

#[test]
fn retired_scratch_reuses_tile_cdf_without_retaining_initial_frame_arc() {
    let payload = [0x80];
    let framing = one_tile_framing(&payload);
    let initial = Arc::new(FrameCdfSubset::from_defaults());
    let frame = base_frame().with_initial_cdfs(Arc::clone(&initial));
    let input = input_with_frame(&payload, &framing, frame, DecodeLimits::unlimited());
    let mut scratch = TilePayloadScratch::default();
    let retained_count = Arc::strong_count(&initial);
    let first = plan_tile_payload_boundary_with_storage(
        &input,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    let cdf = std::ptr::from_ref(first.work_units()[0].cdf().tile_cdfs());
    assert_eq!(Arc::strong_count(&initial), retained_count + 1);
    first.retire_into(&mut scratch);
    assert_eq!(Arc::strong_count(&initial), retained_count);

    let second = plan_tile_payload_boundary_with_storage(
        &input,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    assert_eq!(
        std::ptr::from_ref(second.work_units()[0].cdf().tile_cdfs()),
        cdf
    );
}

#[test]
fn continuation_work_unit_storage_survives_repeated_cycles() {
    let first_payload = [0x80];
    let second_payload = [0x00];
    let first_framing = parse_tile_group_framing(&first_payload, 0, 0, 1, false);
    let second_framing = parse_tile_group_framing(&second_payload, 1, 1, 1, false);
    let grid = TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8]);
    let first_frame = TileFrameFacts::new(ObuType::ClosedLoopKey, true, false, 42, false);
    let second_frame = TileFrameFacts::new(ObuType::ClosedLoopKey, true, true, 42, false);
    let first_input = TilePayloadBoundaryInput::new(
        &first_payload,
        ByteOffset::new(17),
        &first_framing,
        grid,
        first_frame,
        DecodeLimits::unlimited(),
    );
    let second_input = TilePayloadBoundaryInput::new(
        &second_payload,
        ByteOffset::new(901),
        &second_framing,
        grid,
        second_frame,
        DecodeLimits::unlimited(),
    );
    let mut scratch = TilePayloadScratch::default();

    let mut first = plan_tile_payload_boundary_with_storage(
        &first_input,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    core::mem::swap(
        &mut scratch.work_units,
        &mut scratch.continuation_work_units,
    );
    let second = plan_tile_payload_boundary_with_storage(
        &second_input,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    first
        .append_continuation(second, &mut scratch.continuation_work_units)
        .unwrap();
    let continuation_ptr = scratch.continuation_work_units.as_ptr();
    first.retire_into(&mut scratch);

    let mut first = plan_tile_payload_boundary_with_storage(
        &first_input,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    core::mem::swap(
        &mut scratch.work_units,
        &mut scratch.continuation_work_units,
    );
    let second = plan_tile_payload_boundary_with_storage(
        &second_input,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    assert_eq!(second.work_units.as_ptr(), continuation_ptr);
    first
        .append_continuation(second, &mut scratch.continuation_work_units)
        .unwrap();
    assert_eq!(first.work_units.len(), 2);
}

#[test]
fn retained_work_unit_vector_grows_from_smaller_capacity() {
    let payload = [0x00, 0x80, 0x00];
    let framing = parse_tile_group_framing(&payload, 0, 1, 1, false);
    let grid = TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8]);
    let input = input_with_grid(&payload, &framing, grid, DecodeLimits::unlimited());
    let mut scratch = TilePayloadScratch::default();
    scratch.work_units.reserve_exact(1);

    let plan = plan_tile_payload_boundary_with_storage(
        &input,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    assert_eq!(plan.work_units().len(), 2);
}

#[test]
fn inverted_tile_group_range_is_unsupported_without_work_units() {
    let payload = [0x80, 0x00];
    let framing = parse_tile_group_framing(&payload, 2, 1, 1, false);
    assert!(framing.tiles.is_empty());

    let error = plan_tile_payload_boundary(&input(&payload, &framing, DecodeLimits::unlimited()))
        .unwrap_err();
    let unsupported = unsupported(&error);

    assert_eq!(
        unsupported.reason(),
        TilePayloadUnsupportedReason::MissingTileFramingRecords
    );
}

#[test]
fn single_nonzero_tile_num_is_rejected_by_grid_lookup() {
    let payload = [0x80];
    let framing = parse_tile_group_framing(&payload, 1, 1, 1, false);
    assert_eq!(framing.tiles.len(), 1);
    assert_eq!(framing.tiles[0].tile_num, 1);

    let error = plan_tile_payload_boundary(&input(&payload, &framing, DecodeLimits::unlimited()))
        .unwrap_err();

    assert_eq!(invalid_grid_tile_num(&error), 1);
}

#[test]
fn malformed_framing_defect_stops_before_symbol_init() {
    let payload = [];
    let framing = parse_tile_group_framing(&payload, 0, 0, 1, false);
    let error = plan_tile_payload_boundary(&input(&payload, &framing, DecodeLimits::unlimited()))
        .unwrap_err();

    let TilePayloadBoundaryError::Malformed(TilePayloadMalformed::FramingDefect(defect)) = error
    else {
        panic!("expected framing defect");
    };
    assert_eq!(defect.label(), "zero-size-tile");
}

#[test]
fn tile_range_out_of_bounds_is_malformed_not_panic() {
    let payload = [0x80];
    let error = check_tile_range(&payload, 0, 0, 2).unwrap_err();

    let TilePayloadBoundaryError::Malformed(TilePayloadMalformed::TileRangeOutOfBounds {
        tile_num,
        tile_data_offset,
        tile_size,
        payload_len,
    }) = error
    else {
        panic!("expected range error");
    };
    assert_eq!(tile_num, 0);
    assert_eq!(tile_data_offset, 0);
    assert_eq!(tile_size, 2);
    assert_eq!(payload_len, 1);
}

#[test]
fn constructed_huge_tile_range_is_rejected_before_slice_indexing() {
    let payload = [0x80];
    let error = check_tile_range(&payload, 0, u64::MAX, 1).unwrap_err();
    let limit = limit_error(&error);

    assert_eq!(limit.name(), DecodeLimitName::MaxTilePayloadBytes);
    assert_eq!(limit.op(), Some(DecodeLimitOp::Add));
}

#[test]
fn payload_and_tile_count_limits_are_enforced_first() {
    let payload = [0x80, 0x00];
    let framing = one_tile_framing(&payload);
    let payload_limited =
        DecodeLimits::unlimited().with_max_tile_payload_bytes(DecodeLimitThreshold::Max(1));
    let error =
        plan_tile_payload_boundary(&input(&payload, &framing, payload_limited)).unwrap_err();
    let limit = limit_error(&error);
    assert_eq!(limit.name(), DecodeLimitName::MaxTilePayloadBytes);
    assert_eq!(limit.actual(), Some(2));

    let tile_count_limited =
        DecodeLimits::unlimited().with_max_tile_count(DecodeLimitThreshold::Max(0));
    let error =
        plan_tile_payload_boundary(&input(&payload, &framing, tile_count_limited)).unwrap_err();
    let limit = limit_error(&error);
    assert_eq!(limit.name(), DecodeLimitName::MaxTileCount);
    assert_eq!(limit.actual(), Some(1));

    let exact = DecodeLimits::unlimited()
        .with_max_tile_payload_bytes(MAX(2))
        .with_max_tile_count(MAX(1));
    assert!(plan_tile_payload_boundary(&input(&payload, &framing, exact)).is_ok());
}

#[test]
fn tile_payload_limit_is_per_framed_tile_not_group_payload() {
    let payload = [0x00, 0x80, 0x80];
    let framing = parse_tile_group_framing(&payload, 0, 1, 1, false);
    assert_eq!(framing.tiles.len(), 2);
    assert!(framing.tiles.iter().all(|tile| tile.tile_size == 1));

    let limits = DecodeLimits::unlimited().with_max_tile_payload_bytes(MAX(1));
    let grid = TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8]);
    let plan =
        plan_tile_payload_boundary(&input_with_grid(&payload, &framing, grid, limits)).unwrap();

    assert_eq!(plan.work_units().len(), 2);
}

#[test]
fn frame_tile_count_limit_uses_grid_not_current_group_len() {
    let payload = [0x80];
    let framing = parse_tile_group_framing(&payload, 1, 1, 1, false);
    assert_eq!(framing.tiles.len(), 1);

    let input = input_with_grid(
        &payload,
        &framing,
        TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8]),
        DecodeLimits::unlimited().with_max_tile_count(MAX(1)),
    );
    let error = plan_tile_payload_boundary(&input).unwrap_err();
    let limit = limit_error(&error);

    assert_eq!(limit.name(), DecodeLimitName::MaxTileCount);
    assert_eq!(limit.actual(), Some(2));
}

#[test]
fn minimal_tier_admission_and_rejections_are_structured() {
    let payload = [0x80];
    let framing = one_tile_framing(&payload);
    let open_loop_key = TileFrameFacts::new(ObuType::OpenLoopKey, true, true, 0, false);
    let input = input_with_frame(&payload, &framing, open_loop_key, DecodeLimits::unlimited());
    let plan = plan_tile_payload_boundary(&input).unwrap();
    assert_eq!(plan.work_units().len(), 1);
    assert_eq!(plan.work_units()[0].tile_num(), 0);
    assert_eq!(
        plan.resolved_tile_bytes(&plan.work_units()[0]).unwrap(),
        &payload
    );
    assert!(plan.reaches_last_tile_group());

    let cases = vec![
        (
            TileFrameFacts::new(ObuType::Padding, true, true, 0, false),
            TilePayloadUnsupportedReason::NonClosedLoopKey,
        ),
        (
            TileFrameFacts::new(ObuType::ClosedLoopKey, false, true, 0, false),
            TilePayloadUnsupportedReason::NonIntraFrame,
        ),
    ];

    for (frame, reason) in cases {
        let input = input_with_frame(&payload, &framing, frame, DecodeLimits::unlimited());
        let error = plan_tile_payload_boundary(&input).unwrap_err();
        let unsupported = unsupported(&error);
        assert_eq!(unsupported.reason(), reason);
        assert_eq!(unsupported.byte_offset(), ByteOffset::new(256));
        assert!(!unsupported.message().is_empty());
    }
}

#[test]
fn invalid_grid_and_offset_overflow_are_structured() {
    let payload = [0x80];
    let framing = one_tile_framing(&payload);
    let input = input_with_grid(
        &payload,
        &framing,
        TileGridFacts::new(1, 1, &[0], &[0, 8]),
        DecodeLimits::unlimited(),
    );
    let error = plan_tile_payload_boundary(&input).unwrap_err();
    assert_eq!(invalid_grid_tile_num(&error), 0);

    let overflow = checked_byte_offset(
        ByteOffset::new(u64::MAX),
        1,
        DecodeLimitName::MaxTilePayloadBytes,
    )
    .unwrap_err();
    assert_eq!(overflow.name(), DecodeLimitName::MaxTilePayloadBytes);
    assert_eq!(overflow.op(), Some(DecodeLimitOp::Add));

    let span_overflow = checked_byte_span(
        ByteOffset::new(u64::MAX),
        1,
        DecodeLimitName::MaxTilePayloadBytes,
    )
    .unwrap_err();
    assert_eq!(span_overflow.name(), DecodeLimitName::MaxTilePayloadBytes);
    assert_eq!(span_overflow.op(), Some(DecodeLimitOp::Add));
}

#[test]
fn non_increasing_mi_grid_ranges_are_invalid() {
    let payload = [0x80];
    let framing = one_tile_framing(&payload);
    let grids = [
        TileGridFacts::new(1, 1, &[0, 16], &[8, 8]),
        TileGridFacts::new(1, 1, &[0, 16], &[8, 0]),
        TileGridFacts::new(1, 1, &[4, 4], &[0, 8]),
        TileGridFacts::new(1, 1, &[16, 0], &[0, 8]),
    ];

    for grid in grids {
        let input = input_with_grid(&payload, &framing, grid, DecodeLimits::unlimited());
        let error = plan_tile_payload_boundary(&input).unwrap_err();
        assert_eq!(invalid_grid_tile_num(&error), 0);
    }
}

#[test]
fn arbitrary_small_inputs_do_not_panic() {
    for len in 0..=8usize {
        let payload = vec![0x80; len];
        let framing = one_tile_framing(&payload);
        let _ = plan_tile_payload_boundary(&input(&payload, &framing, DecodeLimits::unlimited()));
    }
}
