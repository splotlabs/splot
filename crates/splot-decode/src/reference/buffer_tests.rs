// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::pipeline::frame_store::FrameStore;
use crate::pipeline::{PipelineDecodedFrame, PipelineFrame};
use crate::test_support::decoded_frame;
use splot_core::headers::frame::{FrameType, RefSlotState};
use splot_recon::SharedFrame;
use std::sync::Arc;

fn key_update() -> FrameRefUpdate<'static> {
    let mut facts = RefSlotFacts::minimal(64, 64, 0);
    facts.base_q_idx = 70;
    facts.delta_q_u_ac = -2;
    facts.delta_q_v_ac = 3;
    facts.lr_frame_filter_class_counts = [1, 0, 0];
    FrameRefUpdate {
        refresh_frame_flags: 0xFF,
        facts,
        saved_gm: (
            splot_core::headers::frame::IDENTITY_GLOBAL_MOTION.1,
            splot_core::headers::frame::IDENTITY_GLOBAL_MOTION.2,
        ),
        lr_banks: [None; 3],
    }
}

fn inter_update() -> FrameRefUpdate<'static> {
    let mut facts = RefSlotFacts::minimal(64, 64, 1);
    facts.implicit_output_frame = true;
    facts.immediate_output_frame = false;
    facts.base_q_idx = 109;
    facts.delta_q_u_ac = 4;
    facts.delta_q_v_ac = -1;
    facts.frame_type = FrameType::Inter;
    facts.num_total_refs = 1;
    FrameRefUpdate {
        refresh_frame_flags: 1 << 1,
        facts,
        saved_gm: (
            splot_core::headers::frame::IDENTITY_GLOBAL_MOTION.1,
            splot_core::headers::frame::IDENTITY_GLOBAL_MOTION.2,
        ),
        lr_banks: [None; 3],
    }
}

fn valid_count(buf: &RuntimeReferenceBuffer) -> usize {
    (0..buf.len()).filter(|&i| buf.header.is_valid(i)).count()
}

fn pipeline_frame(width: usize, height: usize) -> PipelineFrame {
    PipelineFrame {
        frame: crate::pipeline::inflight::PipelineFrameSlot::completed(
            PipelineDecodedFrame::Eight(SharedFrame::new(decoded_frame(width, height))),
        ),
        display_grain: None,
        output_effects: crate::pipeline::output_effects::FrameOutputEffects::empty(),
        frame_cdfs: crate::prediction::inter::FrameCdfHandle::settled(Arc::new(
            crate::bitstream::tile_payload::FrameCdfSubset::from_defaults(),
        )),
        motion_field: crate::prediction::inter::MotionFieldHandle::pending_with_layout(
            crate::prediction::inter::MotionFieldLayout::new(16, 16, 16).unwrap(),
        ),
        ccso_header: None,
        ccso_grid: crate::prediction::inter::CcsoGridHandle::settled(None),
        segment_ids: crate::prediction::inter::SegmentIdMapHandle::settled(Arc::new(
            crate::bitstream::tile_payload::FrameSegmentIdMap::new(
                height.div_ceil(4),
                width.div_ceil(4),
            )
            .unwrap(),
        )),
        frame_rate: crate::pipeline::PipelineFrameRate {
            numerator: 1,
            denominator: 1,
        },
        extended_layer_id: splot_core::types::ExtendedLayerId::from_bits(0),
        embedded_layer_id: EmbeddedLayerId::BASE,
        temporal_layer_id: TemporalLayerId::BASE,
        props: crate::DataProps::default(),
        provenance: crate::PictureProvenance::TEST,
    }
}

#[test]
fn reset_reuses_only_exclusive_motion_tables_and_clears_the_other_slots() {
    let mut buffer = RuntimeReferenceBuffer::new(8).unwrap();
    let mut update = inter_update();
    update.saved_gm.0[0] = 77;
    buffer.update(0, &update, false);
    let first = Arc::as_ptr(buffer.header.saved_gm.as_ref().unwrap());
    buffer.restart(RuntimeReferenceBuffer::new(4).unwrap());
    buffer.update(1, &key_update(), true);
    assert!(buffer.header.saved_gm.is_none());
    update.refresh_frame_flags = 1;
    update.saved_gm.0[0] = 11;
    buffer.update(2, &update, false);
    let snapshot = buffer.header.saved_gm.clone().unwrap();
    assert_eq!(Arc::as_ptr(&snapshot), first);
    assert_eq!(snapshot[0], update.saved_gm);
    assert_eq!(snapshot[1], key_update().saved_gm);
    buffer.restart(RuntimeReferenceBuffer::new(8).unwrap());
    update.saved_gm.0[0] = 22;
    buffer.update(3, &update, false);
    assert_eq!(snapshot[0].0[0], 11);
    assert_eq!(buffer.header.saved_gm.unwrap()[0].0[0], 22);
}

#[test]
fn refresh_rules_cover_key_inter_and_multi_slot_updates() {
    let mut update = key_update();
    update.refresh_frame_flags = (1 << 2) | (1 << 5);
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &update, false);
    assert!(buf.header.is_valid(2) && buf.header.is_valid(5));
    assert_eq!(valid_count(&buf), 2);
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    assert_eq!(valid_count(&buf), 1);
    assert!(buf.header.is_valid(0) && !buf.header.is_valid(1));
    let f0 = buf.header.valid_facts(0).unwrap();
    assert_eq!(
        (
            f0.base_q_idx,
            buf.header.counters[0],
            f0.delta_q_u_ac,
            f0.delta_q_v_ac,
            buf.frame_index[0],
            f0.lr_frame_filter_class_counts
        ),
        (70, 0, -2, 3, Some(0), [1, 0, 0])
    );
    buf.update(1, &inter_update(), false);
    assert_eq!(valid_count(&buf), 2);
    let f1 = buf.header.valid_facts(1).unwrap();
    assert_eq!(
        (
            f1.order_hint,
            f1.order_hint_lsb,
            f1.implicit_output_frame,
            f1.immediate_output_frame,
            f1.base_q_idx,
            buf.header.counters[1],
            f1.delta_q_u_ac,
            f1.delta_q_v_ac,
            buf.frame_index[1],
            f1.is_inter()
        ),
        (1, 1, true, false, 109, 1, 4, -1, Some(1), true)
    );
}

#[test]
fn open_loop_key_and_closed_loop_key_allowed_frames_and_invalidation() {
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    let mut old = key_update();
    old.refresh_frame_flags = 1;
    buf.update(0, &old, true);
    let mut long_term = key_update();
    long_term.refresh_frame_flags = 1 << 3;
    long_term.facts.long_term_id = Some(7);
    buf.update(1, &long_term, true);
    let mut olk = key_update();
    olk.refresh_frame_flags = 1 << 1;
    buf.update(2, &olk, true);
    buf.note_frame(ObuType::OpenLoopKey, true, &olk);
    let mut leading = inter_update();
    leading.refresh_frame_flags = 1 << 2;
    buf.update(3, &leading, false);
    buf.note_frame(ObuType::LeadingTileGroup, false, &leading);
    buf.prepare_for_frame(ObuType::RegularTileGroup, true);
    assert_eq!(
        [0, 1, 2, 3].map(|s| buf.header.is_valid(s)),
        [false, true, false, true]
    );
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.prepare_for_frame(ObuType::OpenLoopKey, true);
    assert_eq!(buf.allowed_input_slots(), None);
    buf.update(0, &olk, true);
    buf.note_frame(ObuType::OpenLoopKey, true, &olk);
    buf.prepare_for_frame(ObuType::RegularTileGroup, false);
    assert_eq!(buf.allowed_input_slots(), Some(1 << 1));
    let mut co_vcl = inter_update();
    co_vcl.refresh_frame_flags = 1 << 4;
    buf.update(1, &co_vcl, false);
    buf.note_frame(ObuType::RegularTileGroup, false, &co_vcl);
    buf.prepare_for_frame(ObuType::RegularSef, false);
    assert_eq!(buf.allowed_input_slots(), Some((1 << 1) | (1 << 4)));
    buf.prepare_for_frame(ObuType::LeadingTileGroup, false);
    assert_eq!(buf.allowed_input_slots(), None);
    buf.update(2, &leading, false);
    buf.note_frame(ObuType::LeadingTileGroup, false, &leading);
    buf.prepare_for_frame(ObuType::RegularTileGroup, true);
    assert_eq!(buf.allowed_input_slots(), None);
    assert_eq!(
        [1, 2, 4].map(|s| buf.header.is_valid(s)),
        [true, false, true]
    );
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &old, true);
    buf.update(1, &olk, true);
    buf.note_frame(ObuType::OpenLoopKey, true, &olk);
    buf.prepare_for_frame(ObuType::RegularTileGroup, false);
    assert_eq!(buf.allowed_input_slots(), Some(1 << 1));
    buf.prepare_for_frame(ObuType::ClosedLoopKey, true);
    assert_eq!(buf.allowed_input_slots(), None);
    buf.prepare_for_frame(ObuType::RegularTileGroup, false);
    assert_eq!(buf.allowed_input_slots(), None);
    buf.prepare_for_frame(ObuType::RegularTileGroup, true);
    assert!(buf.header.is_valid(0));
}

#[test]
fn refresh_preserves_order_hints_gm_state_and_retained_pipeline_products() {
    let mut update = inter_update();
    update.facts.order_hint = 136;
    update.facts.order_hint_lsb = 8;
    update.facts.num_total_refs = 2;
    update.saved_gm.0[..2].copy_from_slice(&[7, 11]);
    update.saved_gm.1[0] = [131_072, 65_536, 65_600, 256, -128, 65_728];
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    buf.update(1, &update, false);
    let frames = vec![Some(pipeline_frame(64, 64)), Some(pipeline_frame(64, 64))];
    let metadata = buf.state::<u8>(&frames.into()).unwrap();
    let f1 = metadata.header_state.valid_facts(1).unwrap();
    let (gm_hints, gm_params) = metadata.header_state.saved_gm_for(1);
    assert_eq!(
        (
            f1.order_hint,
            f1.order_hint_lsb,
            f1.implicit_output_frame,
            f1.num_total_refs,
            &gm_hints[..2],
            gm_params[0],
        ),
        (
            136,
            8,
            true,
            2,
            &[7, 11][..],
            [131_072, 65_536, 65_600, 256, -128, 65_728]
        )
    );
    let mut prod_update = inter_update();
    prod_update.refresh_frame_flags = 1 << 2;
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &prod_update, false);
    let mut frame = pipeline_frame(64, 64);
    let frame_cdfs = Arc::new(crate::bitstream::tile_payload::FrameCdfSubset::from_defaults());
    frame.frame_cdfs = crate::prediction::inter::FrameCdfHandle::settled(Arc::clone(&frame_cdfs));
    let (_, header) =
        crate::prediction::inter::test_support::fixture_sequence_and_key_core(CCSO_FIXTURE);
    let ccso_header = Arc::new(header);
    frame.ccso_header = Some(Arc::clone(&ccso_header));
    let ccso_grid = unit_grid(1);
    frame.ccso_grid =
        crate::prediction::inter::CcsoGridHandle::settled(Some(Arc::clone(&ccso_grid)));
    let segment_ids =
        Arc::new(crate::bitstream::tile_payload::FrameSegmentIdMap::new(16, 16).unwrap());
    frame.segment_ids =
        crate::prediction::inter::SegmentIdMapHandle::settled(Arc::clone(&segment_ids));
    let motion_field = crate::prediction::inter::TemporalMotionField::new(16, 16).unwrap();
    frame.motion_field = crate::prediction::inter::MotionFieldHandle::settled(motion_field);
    let mf_arc = Arc::clone(frame.motion_field.field().unwrap());
    let metadata = buf.state::<u8>(&vec![Some(frame)].into()).unwrap();
    assert!(Arc::ptr_eq(
        metadata.ref_frame_cdfs[2]
            .as_ref()
            .unwrap()
            .product()
            .unwrap(),
        &frame_cdfs
    ));
    assert!(Arc::ptr_eq(
        metadata.ref_ccso_headers[2].as_ref().unwrap(),
        &ccso_header
    ));
    assert!(Arc::ptr_eq(
        reused_product(metadata.ref_ccso_unit_grids[2].as_ref()).unwrap(),
        &ccso_grid
    ));
    assert!(Arc::ptr_eq(
        metadata.ref_segment_ids[2]
            .as_ref()
            .unwrap()
            .product()
            .unwrap(),
        &segment_ids
    ));
    assert!(Arc::ptr_eq(
        metadata.ref_motion_fields[2]
            .as_ref()
            .unwrap()
            .field()
            .unwrap(),
        &mf_arc
    ));
    assert!(
        metadata.ref_frame_cdfs[0].is_none()
            && metadata.ref_ccso_headers[0].is_none()
            && metadata.ref_ccso_unit_grids[0].is_none()
            && metadata.ref_segment_ids[0].is_none()
            && metadata.ref_motion_fields[0].is_none()
    );
}

#[test]
fn retention_bounds_and_reference_state_error_paths() {
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    let mut update = inter_update();
    update.refresh_frame_flags = (1 << 1) | (1 << 2);
    buf.update(1, &update, false);
    assert!(buf.retains(0) && buf.retains(1));
    update.refresh_frame_flags = 1 << 1;
    buf.update(2, &update, false);
    assert!(buf.retains(1));
    update.refresh_frame_flags = 1 << 2;
    buf.update(3, &update, false);
    assert!(!buf.retains(1));
    assert!(matches!(
        RuntimeReferenceBuffer::new(0),
        Err(crate::DecodeError::Reconstruction {
            source: splot_recon::ReconError::InvalidReferenceStoreCapacity {
                capacity: 0,
                max_slots: ReferenceSlot::MAX_SLOTS
            }
        })
    ));
    let buf = RuntimeReferenceBuffer::new(8).unwrap();
    assert!(matches!(
        buf.frame_index_for_slot(8),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::SlotOutOfRange {
                slot: 8,
                slot_count: 8
            }
        })
    ));
    assert!(matches!(
        buf.frame_index_for_slot(0),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::MissingFrame { slot: 0 }
        })
    ));
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.header.slots[0] = RefSlotState::Valid(RefSlotFacts::minimal(64, 64, 0));
    assert!(matches!(
        buf.state::<u8>(&Vec::new().into()),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::MissingFrame { slot: 0 }
        })
    ));
    buf.frame_index[0] = Some(3);
    assert!(matches!(
        buf.state::<u8>(&Vec::new().into()),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::FrameIndexOutOfRange {
                slot: 0,
                frame_index: 3,
                frame_count: 0
            }
        })
    ));
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    assert!(matches!(
        buf.state::<u8>(&vec![None].into()),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::MissingFrame { slot: 0 }
        })
    ));
    assert!(matches!(
        buf.state::<u16>(&vec![Some(pipeline_frame(64, 64))].into()),
        Err(crate::DecodeError::UnsupportedFeature { unsupported })
            if unsupported.reason() == "unsupported_8bit_reference_for_10bit_decode"
    ));
    assert!(matches!(
        buf.state::<u8>(&vec![Some(pipeline_frame(32, 64))].into()),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::FrameSizeMismatch {
                slot: 0,
                frame_index: 0,
                expected_width: 64,
                expected_height: 64,
                actual_width: 32,
                actual_height: 64
            }
        })
    ));
}

#[test]
fn sef_eligibility_counter_advance_and_restricted_switch() {
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    assert!(matches!(
        buf.mark_sef_derive_output(0, false),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::ShowExistingFrameIneligible { slot: 0 }
        })
    ));
    let mut hidden = inter_update();
    hidden.facts.implicit_output_frame = false;
    hidden.facts.immediate_output_frame = false;
    buf.update(1, &hidden, false);
    buf.mark_sef_derive_output(1, false).unwrap();
    assert!(matches!(
        buf.mark_sef_derive_output(1, false),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::ShowExistingFrameIneligible { slot: 1 }
        })
    ));
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    buf.note_show_existing();
    buf.update(1, &inter_update(), false);
    assert_eq!(buf.header.counters[1], 2);
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), false);
    let current = EmbeddedLayerId::from_bits(0);
    let presence =
        splot_core::headers::sequence::MLayerDependencyMap::default_for(current).presence_map();
    let restricted = buf.restrict_references_for_switch(current, presence);
    assert_eq!(restricted, (0..8).collect::<Vec<_>>());
    assert!((0..8).all(|i| buf.header.valid_facts(i).unwrap().order_hint == u32::MAX));
}

#[test]
fn a_held_snapshot_keeps_its_frame_filter_taps_across_a_refresh() {
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    assert!(buf.header.lr_frame_filter_taps.is_none());
    let coeffs = |tap: i16| InlineVec::from_iter_checked([tap]).unwrap();
    let banks = [5, 9, 7].map(|tap| WienerNsFrameFilterBank {
        classes: InlineVec::from_iter_checked([
            splot_core::headers::frame::WienerNsFrameFilterClass {
                coeffs: coeffs(tap),
                ..Default::default()
            },
        ])
        .unwrap(),
    });
    let mut update = inter_update();
    update.lr_banks[0] = Some(&banks[0]);
    buf.update(1, &update, false);
    let frames: FrameStore = (0..=4)
        .map(|_| Some(pipeline_frame(64, 64)))
        .collect::<Vec<_>>()
        .into();
    let held = buf.state::<u8>(&frames).unwrap();
    update.lr_banks[0] = Some(&banks[1]);
    buf.update(2, &update, false);
    let fresh = buf.state::<u8>(&frames).unwrap();
    let taps = |meta: &InterReferenceState<u8>, slot: usize| {
        meta.header_state.lr_frame_filter_taps.as_ref().unwrap()[slot]
    };
    assert_eq!(taps(&held, 1)[0][0], coeffs(5));
    assert_eq!(taps(&fresh, 1)[0][0], coeffs(9));
    assert!(taps(&fresh, 0)[0].is_empty());
    drop(held);
    update.lr_banks[0] = Some(&banks[2]);
    buf.update(3, &update, false);
    let reused = buf.state::<u8>(&frames).unwrap();
    assert_eq!(taps(&fresh, 1)[0][0], coeffs(9));
    assert_eq!(taps(&reused, 1)[0][0], coeffs(7));
    assert_eq!(buf.lr_frame_filter_spares.len(), 1);
    update.lr_banks[0] = None;
    buf.update(4, &update, false);
    let cleared = buf.state::<u8>(&frames).unwrap();
    assert!(taps(&cleared, 1)[0].is_empty());
    assert_eq!(taps(&reused, 1)[0][0], coeffs(7));

    let spare = reused
        .header_state
        .lr_frame_filter_taps
        .as_ref()
        .unwrap()
        .as_ptr();
    drop(reused);
    buf.restart(RuntimeReferenceBuffer::new(8).unwrap());
    assert!(buf.header.lr_frame_filter_taps.is_none());
    update.refresh_frame_flags = 1;
    update.lr_banks[0] = Some(&banks[0]);
    buf.update(0, &update, false);
    let restarted = buf.header.lr_frame_filter_taps.as_ref().unwrap();
    assert_eq!(restarted.as_ptr(), spare);
    assert_eq!(restarted[0][0][0], coeffs(5));
    assert_eq!(restarted[1], NO_LR_FRAME_FILTER_TAPS);
    assert_eq!(taps(&fresh, 1)[0][0], coeffs(9));
    assert!(taps(&cleared, 1)[0].is_empty());

    buf.restart(RuntimeReferenceBuffer::new(8).unwrap());
    update.refresh_frame_flags = 2;
    buf.update(1, &update, false);
    let active = buf.header.lr_frame_filter_taps.as_ref().unwrap();
    assert_eq!(active.as_ptr(), spare);
    assert_eq!(active[0], NO_LR_FRAME_FILTER_TAPS);
}

const CCSO_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
);

fn unit_grid(seed: u8) -> Arc<crate::filters::ccso::CcsoUnitGrid> {
    let blocks = std::array::from_fn(|plane| {
        (0..6)
            .map(|cell| seed.wrapping_add(plane as u8 * 7).wrapping_add(cell as u8))
            .collect()
    });
    Arc::new(crate::filters::ccso::CcsoUnitGrid::new(true, 2, [true; 3], blocks, 2, 3).unwrap())
}

fn ccso_frame(
    header: &splot_core::headers::frame::FrameHeaderCore,
    seed: u8,
) -> (
    PipelineFrame,
    Arc<splot_core::headers::frame::FrameHeaderCore>,
    Arc<crate::filters::ccso::CcsoUnitGrid>,
) {
    let mut h = header.clone();
    for plane in &mut h.ccso_params.as_mut().unwrap().planes {
        plane.ccso_scale_idx = Some(seed & 3);
    }
    let header_arc = Arc::new(h);
    let grid = unit_grid(seed);
    let mut frame = pipeline_frame(64, 64);
    frame.ccso_header = Some(Arc::clone(&header_arc));
    frame.ccso_grid = crate::prediction::inter::CcsoGridHandle::settled(Some(Arc::clone(&grid)));
    (frame, header_arc, grid)
}

fn reuse_header(
    base: &splot_core::headers::frame::FrameHeaderCore,
    ref_frame_idx: [u32; 3],
    plane_refs: [Option<u32>; 3],
) -> splot_core::headers::frame::FrameHeaderCore {
    let mut core = base.clone();
    let mut inter = splot_core::headers::frame::InterControl::default();
    inter.ref_frame_idx = ref_frame_idx.into_iter().collect();
    core.inter = Some(inter);
    let ccso = core.ccso_params.as_mut().unwrap();
    ccso.ccso_frame_flag = Some(true);
    ccso.planes = InlineVec::from_iter_checked(plane_refs.map(|reference| {
        splot_core::headers::frame::CcsoPlaneParams {
            ccso_planes: true,
            sb_reuse_ccso: reference.is_some(),
            ccso_ref_idx: reference,
            ..Default::default()
        }
    }))
    .unwrap();
    core
}

fn reused_product(
    handle: Option<&crate::prediction::inter::CcsoGridHandle>,
) -> Option<&Arc<crate::filters::ccso::CcsoUnitGrid>> {
    handle
        .and_then(crate::prediction::inter::CcsoGridHandle::product)
        .and_then(Option::as_ref)
}

#[test]
fn sb_reuse_tracks_sef_and_isolates_new_sequence() {
    let (mut sequence, base) =
        crate::prediction::inter::test_support::fixture_sequence_and_key_core(CCSO_FIXTURE);
    sequence.filter.as_mut().unwrap().enable_ccso = true;
    let (key_frame, key_hdr, key_grid) = ccso_frame(&base, 1);
    let (inter_frame, inter_hdr, inter_grid) = ccso_frame(&base, 2);
    let (new_key_frame, new_key_hdr, new_key_grid) = ccso_frame(&base, 3);
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    buf.update(1, &inter_update(), false);
    let frames: FrameStore = vec![Some(key_frame), Some(inter_frame), Some(new_key_frame)].into();
    let reuse = reuse_header(&base, [1, 0, 0], [Some(0), Some(1), None]);
    let before = buf.state::<u8>(&frames).unwrap();
    let grids_before = crate::prediction::inter::reused_ccso_grids(&reuse, &sequence, &before);
    buf.note_show_existing();
    let after = buf.state::<u8>(&frames).unwrap();
    let grids_after = crate::prediction::inter::reused_ccso_grids(&reuse, &sequence, &after);
    assert_eq!(
        (0..after.header_state.active_len())
            .filter(|&i| after.header_state.is_valid(i))
            .count(),
        2
    );
    assert!(Arc::ptr_eq(
        after.ref_ccso_headers[0].as_ref().unwrap(),
        &key_hdr
    ));
    assert!(Arc::ptr_eq(
        after.ref_ccso_headers[1].as_ref().unwrap(),
        &inter_hdr
    ));
    assert!(Arc::ptr_eq(
        reused_product(grids_after[0].as_ref()).unwrap(),
        &inter_grid
    ));
    assert!(Arc::ptr_eq(
        reused_product(grids_after[1].as_ref()).unwrap(),
        &key_grid
    ));
    assert!(grids_after[2].is_none());
    for plane in [0, 1] {
        assert!(Arc::ptr_eq(
            reused_product(grids_before[plane].as_ref()).unwrap(),
            reused_product(grids_after[plane].as_ref()).unwrap(),
        ));
    }
    let mut fresh = RuntimeReferenceBuffer::new(8).unwrap();
    fresh.update(2, &key_update(), true);
    let state = fresh.state::<u8>(&frames).unwrap();
    let reuse_all = reuse_header(&base, [1, 0, 0], [Some(0), Some(1), Some(2)]);
    let grids = crate::prediction::inter::reused_ccso_grids(&reuse_all, &sequence, &state);
    assert!(!fresh.retains(0) && !fresh.retains(1) && fresh.retains(2));
    assert!(Arc::ptr_eq(
        state.ref_ccso_headers[0].as_ref().unwrap(),
        &new_key_hdr
    ));
    assert!(state.ref_ccso_headers[1..].iter().all(Option::is_none));
    assert!(grids[0].is_none());
    assert!(Arc::ptr_eq(
        reused_product(grids[1].as_ref()).unwrap(),
        &new_key_grid
    ));
    assert!(Arc::ptr_eq(
        reused_product(grids[2].as_ref()).unwrap(),
        &new_key_grid
    ));
}
