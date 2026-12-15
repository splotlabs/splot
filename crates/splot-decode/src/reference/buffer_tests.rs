// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{FrameCdfSubset, FrameSegmentIdMap};
use crate::filters::ccso::CcsoUnitGrid;
use crate::pipeline::frame_store::FrameStore;
use crate::pipeline::inflight::PipelineFrameSlot;
use crate::pipeline::output_effects::FrameOutputEffects;
use crate::pipeline::{PipelineDecodedFrame, PipelineFrame, PipelineFrameRate};
use crate::prediction::inter::{
    CcsoGridHandle, FrameCdfHandle, MotionFieldHandle, MotionFieldLayout, SegmentIdMapHandle,
    TemporalMotionField, reused_ccso_grids,
};
use crate::test_support::decoded_frame;
use crate::{DataProps, DecodeError as E, DecodeReferenceStateError as RefE, PictureProvenance};
use splot_core::headers::frame::{
    CcsoPlaneParams, FrameType, IDENTITY_GLOBAL_MOTION as ID_GM, InterControl, RefSlotState,
    WienerNsFrameFilterClass,
};
use splot_core::headers::sequence::MLayerDependencyMap;
use splot_core::types::ExtendedLayerId;
use splot_recon::SharedFrame;
use std::sync::Arc;

const CCSO_FX: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
);

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    fn key_upd(flags: u32) -> FrameRefUpdate<'static> {
        let mut facts = RefSlotFacts::minimal(64, 64, 0);
        (facts.base_q_idx, facts.delta_q_u_ac, facts.delta_q_v_ac, facts.lr_frame_filter_class_counts) = (70, -2, 3, [1, 0, 0]);
        FrameRefUpdate { refresh_frame_flags: flags, facts, saved_gm: (ID_GM.1, ID_GM.2), lr_banks: [None; 3] }
    }
    fn inter_upd(flags: u32) -> FrameRefUpdate<'static> {
        let mut facts = RefSlotFacts::minimal(64, 64, 1);
        (facts.implicit_output_frame, facts.immediate_output_frame) = (true, false);
        (facts.base_q_idx, facts.delta_q_u_ac, facts.delta_q_v_ac, facts.frame_type, facts.num_total_refs) = (109, 4, -1, FrameType::Inter, 1);
        FrameRefUpdate { refresh_frame_flags: flags, facts, saved_gm: (ID_GM.1, ID_GM.2), lr_banks: [None; 3] }
    }
    fn buf8() -> RuntimeReferenceBuffer { RuntimeReferenceBuffer::new(8).unwrap() }
    fn valid_n(b: &RuntimeReferenceBuffer) -> usize { (0..b.len()).filter(|&i| b.header.is_valid(i)).count() }
    fn pframe(w: usize, h: usize) -> PipelineFrame {
        let df = SharedFrame::new(decoded_frame(w, h));
        let seg = FrameSegmentIdMap::new(h.div_ceil(4), w.div_ceil(4)).unwrap();
        let mfl = MotionFieldLayout::new(16, 16, 16).unwrap();
        PipelineFrame {
            frame: PipelineFrameSlot::completed(PipelineDecodedFrame::Eight(df)), display_grain: None,
            output_effects: FrameOutputEffects::empty(), frame_cdfs: FrameCdfHandle::settled(Arc::new(FrameCdfSubset::from_defaults())),
            motion_field: MotionFieldHandle::pending_with_layout(mfl), ccso_header: None, ccso_grid: CcsoGridHandle::settled(None),
            segment_ids: SegmentIdMapHandle::settled(Arc::new(seg)), frame_rate: PipelineFrameRate { numerator: 1, denominator: 1 },
            extended_layer_id: ExtendedLayerId::from_bits(0), embedded_layer_id: EmbeddedLayerId::BASE,
            temporal_layer_id: TemporalLayerId::BASE, props: DataProps::default(), provenance: PictureProvenance::TEST,
        }
    }
    fn unit_grid(seed: u8) -> Arc<CcsoUnitGrid> {
        let blks = std::array::from_fn(|p| (0..6).map(|c| seed.wrapping_add(p as u8 * 7 + c as u8)).collect());
        Arc::new(CcsoUnitGrid::new(true, 2, [true; 3], blks, 2, 3).unwrap())
    }
    fn rgrid(h: Option<&CcsoGridHandle>) -> Option<&Arc<CcsoUnitGrid>> { h.and_then(CcsoGridHandle::product).and_then(Option::as_ref) }
    fn ref_err<T>(res: Result<T>, exp: &RefE) { assert!(matches!(res, Err(E::ReferenceState { source }) if source == *exp)); }
    fn eq_arc<T>(a: Option<&Arc<T>>, b: &Arc<T>) -> bool { Arc::ptr_eq(a.unwrap(), b) }
}

test_fns! {
    fn reset_refresh_open_loop_key_and_sef_rules() {
        let (mut buf, mut upd) = (buf8(), inter_upd(2));
        upd.saved_gm.0[0] = 77;
        buf.update(0, &upd, false);
        let first = Arc::as_ptr(buf.header.saved_gm.as_ref().unwrap());
        buf.restart(RuntimeReferenceBuffer::new(4).unwrap());
        buf.update(1, &key_upd(0xFF), true);
        assert!(buf.header.saved_gm.is_none());
        (upd.refresh_frame_flags, upd.saved_gm.0[0]) = (1, 11);
        buf.update(2, &upd, false);
        let snap = buf.header.saved_gm.clone().unwrap();
        assert_eq!((Arc::as_ptr(&snap), snap[0], snap[1]), (first, upd.saved_gm, key_upd(0xFF).saved_gm));
        buf.restart(buf8());
        upd.saved_gm.0[0] = 22;
        buf.update(3, &upd, false);
        assert_eq!((snap[0].0[0], buf.header.saved_gm.unwrap()[0].0[0]), (11, 22));

        let mut buf = buf8();
        buf.update(0, &key_upd((1 << 2) | (1 << 5)), false);
        assert_eq!((buf.header.is_valid(2), buf.header.is_valid(5), valid_n(&buf)), (true, true, 2));

        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), true);
        let f0 = buf.header.valid_facts(0).unwrap();
        assert_eq!((valid_n(&buf), buf.header.is_valid(1), buf.frame_index[0], f0.lr_frame_filter_class_counts), (1, false, Some(0), [1, 0, 0]));
        assert_eq!((f0.base_q_idx, buf.header.counters[0], f0.delta_q_u_ac, f0.delta_q_v_ac), (70, 0, -2, 3));
        buf.update(1, &inter_upd(2), false);
        let f1 = buf.header.valid_facts(1).unwrap();
        assert_eq!((valid_n(&buf), f1.order_hint, f1.order_hint_lsb, f1.is_inter(), f1.implicit_output_frame, f1.immediate_output_frame), (2, 1, 1, true, true, false));
        assert_eq!((f1.base_q_idx, buf.header.counters[1], f1.delta_q_u_ac, f1.delta_q_v_ac, buf.frame_index[1]), (109, 1, 4, -1, Some(1)));

        let (old, mut lt, olk, lead, co) = (key_upd(1), key_upd(1 << 3), key_upd(1 << 1), inter_upd(1 << 2), inter_upd(1 << 4));
        lt.facts.long_term_id = Some(7);

        let mut buf = buf8();
        for (i, u, k) in [(0, &old, true), (1, &lt, true), (2, &olk, true)] { buf.update(i, u, k); }
        buf.note_frame(ObuType::OpenLoopKey, true, &olk);
        buf.update(3, &lead, false);
        buf.note_frame(ObuType::LeadingTileGroup, false, &lead);
        buf.prepare_for_frame(ObuType::RegularTileGroup, true);
        assert_eq!([0, 1, 2, 3].map(|s| buf.header.is_valid(s)), [false, true, false, true]);

        let mut buf = buf8();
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
        assert_eq!((buf.allowed_input_slots(), [1, 2, 4].map(|s| buf.header.is_valid(s))), (None, [true, false, true]));

        let mut buf = buf8();
        buf.update(0, &old, true);
        buf.update(1, &olk, true);
        buf.note_frame(ObuType::OpenLoopKey, true, &olk);
        buf.prepare_for_frame(ObuType::RegularTileGroup, false);
        assert_eq!(buf.allowed_input_slots(), Some(1 << 1));
        for (obu, k) in [(ObuType::ClosedLoopKey, true), (ObuType::RegularTileGroup, false), (ObuType::RegularTileGroup, true)] {
            buf.prepare_for_frame(obu, k);
            assert_eq!(buf.allowed_input_slots(), None);
        }
        assert!(buf.header.is_valid(0));

        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), true);
        ref_err(buf.mark_sef_derive_output(0, false), &RefE::ShowExistingFrameIneligible { slot: 0 });
        let mut hid = inter_upd(2);
        (hid.facts.implicit_output_frame, hid.facts.immediate_output_frame) = (false, false);
        buf.update(1, &hid, false);
        buf.mark_sef_derive_output(1, false).unwrap();
        ref_err(buf.mark_sef_derive_output(1, false), &RefE::ShowExistingFrameIneligible { slot: 1 });
        buf.note_show_existing();
        buf.update(2, &inter_upd(2), false);
        assert_eq!(buf.header.counters[1], 3);

        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), false);
        let cur = EmbeddedLayerId::from_bits(0);
        assert_eq!(buf.restrict_references_for_switch(cur, MLayerDependencyMap::default_for(cur).presence_map()), (0..8).collect::<Vec<_>>());
        assert!((0..8).all(|i| buf.header.valid_facts(i).unwrap().order_hint == u32::MAX));
    }

    fn retained_products_error_paths_lr_taps_and_ccso_sb_reuse() {
        let mut upd = inter_upd(2);
        (upd.facts.order_hint, upd.facts.order_hint_lsb, upd.facts.num_total_refs) = (136, 8, 2);
        upd.saved_gm.0[..2].copy_from_slice(&[7, 11]);
        upd.saved_gm.1[0] = [131_072, 65_536, 65_600, 256, -128, 65_728];
        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), true);
        buf.update(1, &upd, false);
        let meta = buf.state::<u8>(&vec![Some(pframe(64, 64)), Some(pframe(64, 64))].into()).unwrap();
        let (f1, (gm_h, gm_p)) = (meta.header_state.valid_facts(1).unwrap(), meta.header_state.saved_gm_for(1));
        assert_eq!((f1.order_hint, f1.order_hint_lsb, f1.num_total_refs, f1.implicit_output_frame), (136, 8, 2, true));
        assert_eq!((&gm_h[..2], gm_p[0]), (&[7, 11][..], [131_072, 65_536, 65_600, 256, -128, 65_728]));

        let (mut seq, base_hdr) = crate::prediction::inter::test_support::fixture_sequence_and_key_core(CCSO_FX);
        let mut buf = buf8();
        buf.update(0, &inter_upd(1 << 2), false);
        let mut fr = pframe(64, 64);
        let (cdfs, chdr, cgrid, segs) = (Arc::new(FrameCdfSubset::from_defaults()), Arc::new(base_hdr.clone()), unit_grid(1), Arc::new(FrameSegmentIdMap::new(16, 16).unwrap()));
        fr.frame_cdfs = FrameCdfHandle::settled(Arc::clone(&cdfs));
        fr.ccso_header = Some(Arc::clone(&chdr));
        fr.ccso_grid = CcsoGridHandle::settled(Some(Arc::clone(&cgrid)));
        fr.segment_ids = SegmentIdMapHandle::settled(Arc::clone(&segs));
        fr.motion_field = MotionFieldHandle::settled(TemporalMotionField::new(16, 16).unwrap());
        let mf = Arc::clone(fr.motion_field.field().unwrap());
        let st = buf.state::<u8>(&vec![Some(fr)].into()).unwrap();
        assert!(eq_arc(st.ref_frame_cdfs[2].as_ref().and_then(FrameCdfHandle::product), &cdfs) && eq_arc(st.ref_ccso_headers[2].as_ref(), &chdr));
        assert!(eq_arc(rgrid(st.ref_ccso_unit_grids[2].as_ref()), &cgrid) && eq_arc(st.ref_segment_ids[2].as_ref().and_then(SegmentIdMapHandle::product), &segs));
        assert!(eq_arc(st.ref_motion_fields[2].as_ref().and_then(MotionFieldHandle::field), &mf));
        assert!(st.ref_frame_cdfs[0].is_none() && st.ref_ccso_headers[0].is_none() && st.ref_ccso_unit_grids[0].is_none() && st.ref_segment_ids[0].is_none() && st.ref_motion_fields[0].is_none());

        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), true);
        buf.update(1, &inter_upd((1 << 1) | (1 << 2)), false);
        assert!(buf.retains(0) && buf.retains(1));
        buf.update(2, &inter_upd(1 << 1), false);
        assert!(buf.retains(1));
        buf.update(3, &inter_upd(1 << 2), false);
        assert!(!buf.retains(1));
        let cap_err = splot_recon::ReconError::InvalidReferenceStoreCapacity { capacity: 0, max_slots: ReferenceSlot::MAX_SLOTS };
        assert!(matches!(RuntimeReferenceBuffer::new(0), Err(E::Reconstruction { source }) if source == cap_err));
        let mut buf = buf8();
        ref_err(buf.frame_index_for_slot(8), &RefE::SlotOutOfRange { slot: 8, slot_count: 8 });
        ref_err(buf.frame_index_for_slot(0), &RefE::MissingFrame { slot: 0 });
        buf.header.slots[0] = RefSlotState::Valid(RefSlotFacts::minimal(64, 64, 0));
        ref_err(buf.state::<u8>(&Vec::new().into()), &RefE::MissingFrame { slot: 0 });
        buf.frame_index[0] = Some(3);
        ref_err(buf.state::<u8>(&Vec::new().into()), &RefE::FrameIndexOutOfRange { slot: 0, frame_index: 3, frame_count: 0 });
        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), true);
        ref_err(buf.state::<u8>(&vec![None].into()), &RefE::MissingFrame { slot: 0 });
        assert!(matches!(buf.state::<u16>(&vec![Some(pframe(64, 64))].into()), Err(E::UnsupportedFeature { unsupported: u }) if u.reason() == "unsupported_8bit_reference_for_10bit_decode"));
        ref_err(buf.state::<u8>(&vec![Some(pframe(32, 64))].into()), &RefE::FrameSizeMismatch { slot: 0, frame_index: 0, expected_width: 64, expected_height: 64, actual_width: 32, actual_height: 64 });

        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), true);
        assert!(buf.header.lr_frame_filter_taps.is_none());
        let cf = |t: i16| InlineVec::from_iter_checked([t]).unwrap();
        let banks = [5, 9, 7].map(|t| WienerNsFrameFilterBank { classes: InlineVec::from_iter_checked([WienerNsFrameFilterClass { coeffs: cf(t), ..Default::default() }]).unwrap() });
        let mut step = inter_upd(2);
        step.lr_banks[0] = Some(&banks[0]);
        buf.update(1, &step, false);
        let frames: FrameStore = (0..=4).map(|_| Some(pframe(64, 64))).collect::<Vec<_>>().into();
        let held = buf.state::<u8>(&frames).unwrap();
        step.lr_banks[0] = Some(&banks[1]);
        buf.update(2, &step, false);
        let fresh = buf.state::<u8>(&frames).unwrap();
        let taps = |st: &InterReferenceState<u8>, s: usize| st.header_state.lr_frame_filter_taps.as_ref().unwrap()[s];
        assert!(taps(&held, 1)[0][0] == cf(5) && taps(&fresh, 1)[0][0] == cf(9) && taps(&fresh, 0)[0].is_empty());
        drop(held);
        step.lr_banks[0] = Some(&banks[2]);
        buf.update(3, &step, false);
        let reused = buf.state::<u8>(&frames).unwrap();
        assert_eq!((taps(&fresh, 1)[0][0], taps(&reused, 1)[0][0], buf.lr_frame_filter_spares.len()), (cf(9), cf(7), 1));
        step.lr_banks[0] = None;
        buf.update(4, &step, false);
        let cleared = buf.state::<u8>(&frames).unwrap();
        assert!(taps(&cleared, 1)[0].is_empty() && taps(&reused, 1)[0][0] == cf(7));
        let spare = reused.header_state.lr_frame_filter_taps.as_ref().unwrap().as_ptr();
        drop(reused);
        buf.restart(buf8());
        assert!(buf.header.lr_frame_filter_taps.is_none());
        (step.refresh_frame_flags, step.lr_banks[0]) = (1, Some(&banks[0]));
        buf.update(0, &step, false);
        let rest = buf.header.lr_frame_filter_taps.as_ref().unwrap();
        assert_eq!((rest.as_ptr(), rest[0][0][0], rest[1]), (spare, cf(5), NO_LR_FRAME_FILTER_TAPS));
        buf.restart(buf8());
        step.refresh_frame_flags = 2;
        buf.update(1, &step, false);
        let act = buf.header.lr_frame_filter_taps.as_ref().unwrap();
        assert_eq!((act.as_ptr(), act[0]), (spare, NO_LR_FRAME_FILTER_TAPS));

        seq.filter.as_mut().unwrap().enable_ccso = true;
        let ccso_f = |seed: u8| {
            let mut hdr = base_hdr.clone();
            for pl in &mut hdr.ccso_params.as_mut().unwrap().planes { pl.ccso_scale_idx = Some(seed & 3); }
            let (ha, grid, mut frm) = (Arc::new(hdr), unit_grid(seed), pframe(64, 64));
            (frm.ccso_header, frm.ccso_grid) = (Some(Arc::clone(&ha)), CcsoGridHandle::settled(Some(Arc::clone(&grid))));
            (frm, ha, grid)
        };
        let reuse_h = |refs: [u32; 3], prefs: [Option<u32>; 3]| {
            let (mut core, mut inter) = (base_hdr.clone(), InterControl::default());
            inter.ref_frame_idx = refs.into_iter().collect();
            core.inter = Some(inter);
            let cp = core.ccso_params.as_mut().unwrap();
            cp.ccso_frame_flag = Some(true);
            cp.planes = InlineVec::from_iter_checked(prefs.map(|ri| CcsoPlaneParams { ccso_planes: true, sb_reuse_ccso: ri.is_some(), ccso_ref_idx: ri, ..Default::default() })).unwrap();
            core
        };
        let ((kf, kh, kg), (ifrm, ih, ig), (nkf, nkh, nkg)) = (ccso_f(1), ccso_f(2), ccso_f(3));
        let mut buf = buf8();
        buf.update(0, &key_upd(0xFF), true);
        buf.update(1, &inter_upd(2), false);
        let frames: FrameStore = vec![Some(kf), Some(ifrm), Some(nkf)].into();
        let reuse = reuse_h([1, 0, 0], [Some(0), Some(1), None]);
        let gb = reused_ccso_grids(&reuse, &seq, &buf.state::<u8>(&frames).unwrap());
        buf.note_show_existing();
        let after = buf.state::<u8>(&frames).unwrap();
        let ga = reused_ccso_grids(&reuse, &seq, &after);
        assert_eq!((0..after.header_state.active_len()).filter(|&i| after.header_state.is_valid(i)).count(), 2);
        assert!(eq_arc(after.ref_ccso_headers[0].as_ref(), &kh) && eq_arc(after.ref_ccso_headers[1].as_ref(), &ih));
        assert!(eq_arc(rgrid(ga[0].as_ref()), &ig) && eq_arc(rgrid(ga[1].as_ref()), &kg) && ga[2].is_none());
        for pl in [0, 1] { assert!(eq_arc(rgrid(gb[pl].as_ref()), rgrid(ga[pl].as_ref()).unwrap())); }
        let mut fresh = buf8();
        fresh.update(2, &key_upd(0xFF), true);
        let st = fresh.state::<u8>(&frames).unwrap();
        let g2 = reused_ccso_grids(&reuse_h([1, 0, 0], [Some(0), Some(1), Some(2)]), &seq, &st);
        assert!(!fresh.retains(0) && !fresh.retains(1) && fresh.retains(2) && eq_arc(st.ref_ccso_headers[0].as_ref(), &nkh) && st.ref_ccso_headers[1..].iter().all(Option::is_none));
        assert!(g2[0].is_none() && eq_arc(rgrid(g2[1].as_ref()), &nkg) && eq_arc(rgrid(g2[2].as_ref()), &nkg));
    }
}
