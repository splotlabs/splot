// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::DecodeReferenceStateError;
use crate::pipeline::frame_store::FrameStore;
use crate::pipeline::{PipelineDecodedFrame, PipelineFrame};
use crate::test_support::decoded_frame;
use splot_core::headers::frame::{FrameType, RefSlotState};
use splot_recon::SharedFrame;
use std::sync::Arc;

const CCSO_FX: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
);

fn key_update() -> FrameRefUpdate<'static> {
    let mut facts = RefSlotFacts::minimal(64, 64, 0);
    (
        facts.base_q_idx,
        facts.delta_q_u_ac,
        facts.delta_q_v_ac,
        facts.lr_frame_filter_class_counts,
    ) = (70, -2, 3, [1, 0, 0]);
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
    (
        facts.implicit_output_frame,
        facts.immediate_output_frame,
        facts.base_q_idx,
        facts.delta_q_u_ac,
        facts.delta_q_v_ac,
        facts.frame_type,
        facts.num_total_refs,
    ) = (true, false, 109, 4, -1, FrameType::Inter, 1);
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

fn pipeline_frame(w: usize, h: usize) -> PipelineFrame {
    PipelineFrame {
        frame: crate::pipeline::inflight::PipelineFrameSlot::completed(
            PipelineDecodedFrame::Eight(SharedFrame::new(decoded_frame(w, h))),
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
            crate::bitstream::tile_payload::FrameSegmentIdMap::new(h.div_ceil(4), w.div_ceil(4))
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

fn unit_grid(seed: u8) -> Arc<crate::filters::ccso::CcsoUnitGrid> {
    let blocks = std::array::from_fn(|p| {
        (0..6)
            .map(|c| seed.wrapping_add(p as u8 * 7).wrapping_add(c as u8))
            .collect()
    });
    Arc::new(crate::filters::ccso::CcsoUnitGrid::new(true, 2, [true; 3], blocks, 2, 3).unwrap())
}

fn reused_grid(
    h: Option<&crate::prediction::inter::CcsoGridHandle>,
) -> Option<&Arc<crate::filters::ccso::CcsoUnitGrid>> {
    h.and_then(crate::prediction::inter::CcsoGridHandle::product)
        .and_then(Option::as_ref)
}

#[test]
fn reset_refresh_open_loop_key_and_sef_rules() {
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    let mut upd = inter_update();
    upd.saved_gm.0[0] = 77;
    buf.update(0, &upd, false);
    let first = Arc::as_ptr(buf.header.saved_gm.as_ref().unwrap());
    buf.restart(RuntimeReferenceBuffer::new(4).unwrap());
    buf.update(1, &key_update(), true);
    assert!(buf.header.saved_gm.is_none());
    (upd.refresh_frame_flags, upd.saved_gm.0[0]) = (1, 11);
    buf.update(2, &upd, false);
    let snap = buf.header.saved_gm.clone().unwrap();
    assert_eq!(
        (Arc::as_ptr(&snap), snap[0], snap[1]),
        (first, upd.saved_gm, key_update().saved_gm)
    );
    buf.restart(RuntimeReferenceBuffer::new(8).unwrap());
    upd.saved_gm.0[0] = 22;
    buf.update(3, &upd, false);
    assert_eq!(
        (snap[0].0[0], buf.header.saved_gm.unwrap()[0].0[0]),
        (11, 22)
    );

    let mut ku = key_update();
    ku.refresh_frame_flags = (1 << 2) | (1 << 5);
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &ku, false);
    assert_eq!(
        (
            buf.header.is_valid(2),
            buf.header.is_valid(5),
            valid_count(&buf)
        ),
        (true, true, 2)
    );

    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    let f0 = buf.header.valid_facts(0).unwrap();
    assert_eq!(
        (
            valid_count(&buf),
            buf.header.is_valid(1),
            f0.base_q_idx,
            buf.header.counters[0],
            f0.delta_q_u_ac,
            f0.delta_q_v_ac,
            buf.frame_index[0],
            f0.lr_frame_filter_class_counts
        ),
        (1, false, 70, 0, -2, 3, Some(0), [1, 0, 0])
    );
    buf.update(1, &inter_update(), false);
    let f1 = buf.header.valid_facts(1).unwrap();
    assert_eq!(
        (
            valid_count(&buf),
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
        (2, 1, 1, true, false, 109, 1, 4, -1, Some(1), true)
    );

    let mut old = key_update();
    old.refresh_frame_flags = 1;
    let mut lt = key_update();
    (lt.refresh_frame_flags, lt.facts.long_term_id) = (1 << 3, Some(7));
    let mut olk = key_update();
    olk.refresh_frame_flags = 1 << 1;
    let mut lead = inter_update();
    lead.refresh_frame_flags = 1 << 2;
    let mut co = inter_update();
    co.refresh_frame_flags = 1 << 4;

    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &old, true);
    buf.update(1, &lt, true);
    buf.update(2, &olk, true);
    buf.note_frame(ObuType::OpenLoopKey, true, &olk);
    buf.update(3, &lead, false);
    buf.note_frame(ObuType::LeadingTileGroup, false, &lead);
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
    buf.update(1, &co, false);
    buf.note_frame(ObuType::RegularTileGroup, false, &co);
    buf.prepare_for_frame(ObuType::RegularSef, false);
    assert_eq!(buf.allowed_input_slots(), Some((1 << 1) | (1 << 4)));
    buf.prepare_for_frame(ObuType::LeadingTileGroup, false);
    assert_eq!(buf.allowed_input_slots(), None);
    buf.update(2, &lead, false);
    buf.note_frame(ObuType::LeadingTileGroup, false, &lead);
    buf.prepare_for_frame(ObuType::RegularTileGroup, true);
    assert_eq!(
        (
            buf.allowed_input_slots(),
            [1, 2, 4].map(|s| buf.header.is_valid(s))
        ),
        (None, [true, false, true])
    );

    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &old, true);
    buf.update(1, &olk, true);
    buf.note_frame(ObuType::OpenLoopKey, true, &olk);
    buf.prepare_for_frame(ObuType::RegularTileGroup, false);
    assert_eq!(buf.allowed_input_slots(), Some(1 << 1));
    for (obu, key) in [
        (ObuType::ClosedLoopKey, true),
        (ObuType::RegularTileGroup, false),
        (ObuType::RegularTileGroup, true),
    ] {
        buf.prepare_for_frame(obu, key);
        assert_eq!(buf.allowed_input_slots(), None);
    }
    assert!(buf.header.is_valid(0));

    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    assert!(matches!(
        buf.mark_sef_derive_output(0, false),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::ShowExistingFrameIneligible { slot: 0 }
        })
    ));
    let mut hid = inter_update();
    (
        hid.facts.implicit_output_frame,
        hid.facts.immediate_output_frame,
    ) = (false, false);
    buf.update(1, &hid, false);
    buf.mark_sef_derive_output(1, false).unwrap();
    assert!(matches!(
        buf.mark_sef_derive_output(1, false),
        Err(crate::DecodeError::ReferenceState {
            source: DecodeReferenceStateError::ShowExistingFrameIneligible { slot: 1 }
        })
    ));
    buf.note_show_existing();
    buf.update(2, &inter_update(), false);
    assert_eq!(buf.header.counters[1], 3);

    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), false);
    let cur = EmbeddedLayerId::from_bits(0);
    let pres = splot_core::headers::sequence::MLayerDependencyMap::default_for(cur).presence_map();
    assert_eq!(
        buf.restrict_references_for_switch(cur, pres),
        (0..8).collect::<Vec<_>>()
    );
    assert!((0..8).all(|i| buf.header.valid_facts(i).unwrap().order_hint == u32::MAX));
}

#[test]
fn retained_products_error_paths_lr_taps_and_ccso_sb_reuse() {
    let mut upd = inter_update();
    (
        upd.facts.order_hint,
        upd.facts.order_hint_lsb,
        upd.facts.num_total_refs,
    ) = (136, 8, 2);
    upd.saved_gm.0[..2].copy_from_slice(&[7, 11]);
    upd.saved_gm.1[0] = [131_072, 65_536, 65_600, 256, -128, 65_728];
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    buf.update(1, &upd, false);
    let meta = buf
        .state::<u8>(&vec![Some(pipeline_frame(64, 64)), Some(pipeline_frame(64, 64))].into())
        .unwrap();
    let (f1, (gm_h, gm_p)) = (
        meta.header_state.valid_facts(1).unwrap(),
        meta.header_state.saved_gm_for(1),
    );
    assert_eq!(
        (
            f1.order_hint,
            f1.order_hint_lsb,
            f1.implicit_output_frame,
            f1.num_total_refs,
            &gm_h[..2],
            gm_p[0]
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

    let (mut seq, base_hdr) =
        crate::prediction::inter::test_support::fixture_sequence_and_key_core(CCSO_FX);
    let mut pu = inter_update();
    pu.refresh_frame_flags = 1 << 2;
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &pu, false);
    let mut frame = pipeline_frame(64, 64);
    let cdfs = Arc::new(crate::bitstream::tile_payload::FrameCdfSubset::from_defaults());
    let ccso_hdr = Arc::new(base_hdr.clone());
    let ccso_grid = unit_grid(1);
    let segs = Arc::new(crate::bitstream::tile_payload::FrameSegmentIdMap::new(16, 16).unwrap());
    frame.frame_cdfs = crate::prediction::inter::FrameCdfHandle::settled(Arc::clone(&cdfs));
    frame.ccso_header = Some(Arc::clone(&ccso_hdr));
    frame.ccso_grid =
        crate::prediction::inter::CcsoGridHandle::settled(Some(Arc::clone(&ccso_grid)));
    frame.segment_ids = crate::prediction::inter::SegmentIdMapHandle::settled(Arc::clone(&segs));
    frame.motion_field = crate::prediction::inter::MotionFieldHandle::settled(
        crate::prediction::inter::TemporalMotionField::new(16, 16).unwrap(),
    );
    let mf_arc = Arc::clone(frame.motion_field.field().unwrap());
    let meta = buf.state::<u8>(&vec![Some(frame)].into()).unwrap();
    assert!(
        Arc::ptr_eq(
            meta.ref_frame_cdfs[2].as_ref().unwrap().product().unwrap(),
            &cdfs
        ) && Arc::ptr_eq(meta.ref_ccso_headers[2].as_ref().unwrap(), &ccso_hdr)
            && Arc::ptr_eq(
                reused_grid(meta.ref_ccso_unit_grids[2].as_ref()).unwrap(),
                &ccso_grid
            )
            && Arc::ptr_eq(
                meta.ref_segment_ids[2].as_ref().unwrap().product().unwrap(),
                &segs
            )
            && Arc::ptr_eq(
                meta.ref_motion_fields[2].as_ref().unwrap().field().unwrap(),
                &mf_arc
            )
            && meta.ref_frame_cdfs[0].is_none()
            && meta.ref_ccso_headers[0].is_none()
            && meta.ref_ccso_unit_grids[0].is_none()
            && meta.ref_segment_ids[0].is_none()
            && meta.ref_motion_fields[0].is_none()
    );

    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    let mut step = inter_update();
    step.refresh_frame_flags = (1 << 1) | (1 << 2);
    buf.update(1, &step, false);
    assert!(buf.retains(0) && buf.retains(1));
    step.refresh_frame_flags = 1 << 1;
    buf.update(2, &step, false);
    assert!(buf.retains(1));
    step.refresh_frame_flags = 1 << 2;
    buf.update(3, &step, false);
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
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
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
    assert!(
        matches!(buf.state::<u16>(&vec![Some(pipeline_frame(64, 64))].into()), Err(crate::DecodeError::UnsupportedFeature { unsupported }) if unsupported.reason() == "unsupported_8bit_reference_for_10bit_decode")
    );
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

    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    assert!(buf.header.lr_frame_filter_taps.is_none());
    let coeffs = |t: i16| InlineVec::from_iter_checked([t]).unwrap();
    let banks = [5, 9, 7].map(|t| WienerNsFrameFilterBank {
        classes: InlineVec::from_iter_checked([
            splot_core::headers::frame::WienerNsFrameFilterClass {
                coeffs: coeffs(t),
                ..Default::default()
            },
        ])
        .unwrap(),
    });
    let mut step = inter_update();
    step.lr_banks[0] = Some(&banks[0]);
    buf.update(1, &step, false);
    let frames: FrameStore = (0..=4)
        .map(|_| Some(pipeline_frame(64, 64)))
        .collect::<Vec<_>>()
        .into();
    let held = buf.state::<u8>(&frames).unwrap();
    step.lr_banks[0] = Some(&banks[1]);
    buf.update(2, &step, false);
    let fresh = buf.state::<u8>(&frames).unwrap();
    let taps = |state: &InterReferenceState<u8>, slot: usize| {
        state.header_state.lr_frame_filter_taps.as_ref().unwrap()[slot]
    };
    assert_eq!(
        (
            taps(&held, 1)[0][0],
            taps(&fresh, 1)[0][0],
            taps(&fresh, 0)[0].is_empty()
        ),
        (coeffs(5), coeffs(9), true)
    );
    drop(held);
    step.lr_banks[0] = Some(&banks[2]);
    buf.update(3, &step, false);
    let reused = buf.state::<u8>(&frames).unwrap();
    assert_eq!(
        (
            taps(&fresh, 1)[0][0],
            taps(&reused, 1)[0][0],
            buf.lr_frame_filter_spares.len()
        ),
        (coeffs(9), coeffs(7), 1)
    );
    step.lr_banks[0] = None;
    buf.update(4, &step, false);
    let cleared = buf.state::<u8>(&frames).unwrap();
    assert!((taps(&cleared, 1)[0].is_empty()) && taps(&reused, 1)[0][0] == coeffs(7));
    let spare = reused
        .header_state
        .lr_frame_filter_taps
        .as_ref()
        .unwrap()
        .as_ptr();
    drop(reused);
    buf.restart(RuntimeReferenceBuffer::new(8).unwrap());
    assert!(buf.header.lr_frame_filter_taps.is_none());
    (step.refresh_frame_flags, step.lr_banks[0]) = (1, Some(&banks[0]));
    buf.update(0, &step, false);
    let restarted = buf.header.lr_frame_filter_taps.as_ref().unwrap();
    assert_eq!(
        (restarted.as_ptr(), restarted[0][0][0], restarted[1]),
        (spare, coeffs(5), NO_LR_FRAME_FILTER_TAPS)
    );
    buf.restart(RuntimeReferenceBuffer::new(8).unwrap());
    step.refresh_frame_flags = 2;
    buf.update(1, &step, false);
    let active = buf.header.lr_frame_filter_taps.as_ref().unwrap();
    assert_eq!(
        (active.as_ptr(), active[0]),
        (spare, NO_LR_FRAME_FILTER_TAPS)
    );

    seq.filter.as_mut().unwrap().enable_ccso = true;
    let ccso_f = |seed: u8| {
        let mut hdr = base_hdr.clone();
        for plane in &mut hdr.ccso_params.as_mut().unwrap().planes {
            plane.ccso_scale_idx = Some(seed & 3);
        }
        let (ha, grid, mut frm) = (Arc::new(hdr), unit_grid(seed), pipeline_frame(64, 64));
        frm.ccso_header = Some(Arc::clone(&ha));
        frm.ccso_grid = crate::prediction::inter::CcsoGridHandle::settled(Some(Arc::clone(&grid)));
        (frm, ha, grid)
    };
    let reuse_h = |refs: [u32; 3], prefs: [Option<u32>; 3]| {
        let mut core = base_hdr.clone();
        let mut inter = splot_core::headers::frame::InterControl::default();
        inter.ref_frame_idx = refs.into_iter().collect();
        core.inter = Some(inter);
        let ccso = core.ccso_params.as_mut().unwrap();
        ccso.ccso_frame_flag = Some(true);
        ccso.planes = InlineVec::from_iter_checked(prefs.map(|ref_idx| {
            splot_core::headers::frame::CcsoPlaneParams {
                ccso_planes: true,
                sb_reuse_ccso: ref_idx.is_some(),
                ccso_ref_idx: ref_idx,
                ..Default::default()
            }
        }))
        .unwrap();
        core
    };
    let ((kf, kh, kg), (ifrm, ih, ig), (nkf, nkh, nkg)) = (ccso_f(1), ccso_f(2), ccso_f(3));
    let mut buf = RuntimeReferenceBuffer::new(8).unwrap();
    buf.update(0, &key_update(), true);
    buf.update(1, &inter_update(), false);
    let frames: FrameStore = vec![Some(kf), Some(ifrm), Some(nkf)].into();
    let reuse = reuse_h([1, 0, 0], [Some(0), Some(1), None]);
    let gb = crate::prediction::inter::reused_ccso_grids(
        &reuse,
        &seq,
        &buf.state::<u8>(&frames).unwrap(),
    );
    buf.note_show_existing();
    let after = buf.state::<u8>(&frames).unwrap();
    let ga = crate::prediction::inter::reused_ccso_grids(&reuse, &seq, &after);
    assert_eq!(
        (0..after.header_state.active_len())
            .filter(|&i| after.header_state.is_valid(i))
            .count(),
        2
    );
    assert!(
        Arc::ptr_eq(after.ref_ccso_headers[0].as_ref().unwrap(), &kh)
            && Arc::ptr_eq(after.ref_ccso_headers[1].as_ref().unwrap(), &ih)
    );
    assert!(
        Arc::ptr_eq(reused_grid(ga[0].as_ref()).unwrap(), &ig)
            && Arc::ptr_eq(reused_grid(ga[1].as_ref()).unwrap(), &kg)
            && ga[2].is_none()
    );
    for p in [0, 1] {
        assert!(Arc::ptr_eq(
            reused_grid(gb[p].as_ref()).unwrap(),
            reused_grid(ga[p].as_ref()).unwrap()
        ));
    }
    let mut fresh = RuntimeReferenceBuffer::new(8).unwrap();
    fresh.update(2, &key_update(), true);
    let st = fresh.state::<u8>(&frames).unwrap();
    let g2 = crate::prediction::inter::reused_ccso_grids(
        &reuse_h([1, 0, 0], [Some(0), Some(1), Some(2)]),
        &seq,
        &st,
    );
    assert!(
        !fresh.retains(0)
            && !fresh.retains(1)
            && fresh.retains(2)
            && Arc::ptr_eq(st.ref_ccso_headers[0].as_ref().unwrap(), &nkh)
            && st.ref_ccso_headers[1..].iter().all(Option::is_none)
    );
    assert!(
        g2[0].is_none()
            && Arc::ptr_eq(reused_grid(g2[1].as_ref()).unwrap(), &nkg)
            && Arc::ptr_eq(reused_grid(g2[2].as_ref()).unwrap(), &nkg)
    );
}
