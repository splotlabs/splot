// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bound-derivation, admission and settle-classification tests for
//! [`super::RowReferenceGate`].

use super::super::super::mc::mc_planes;
use super::super::super::mv_scaling::derive_plane_scaling;
use super::super::super::reference::subpel_last_reference_row;
use super::super::super::{
    BawpSyntax, InterBlock, MotionVector, PlacedInterBlock, ReconInterpolationFilter,
};
use super::*;
use splot_recon::{
    BitDepth, DecodedFrameInfo, IDENTITY_WARP_PARAMS, OutputIndex, PixelFormat, PlaneRect,
    PlaneSize, SubpelPredictParams, WARPED_BLOCK_SIZE,
};

const FRAME_WIDTH: usize = 1920;
const FRAME_HEIGHT: usize = 1080;

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    fn info(w: usize, h: usize) -> DecodedFrameInfo { cropped_info(w, h, 0) }

    fn cropped_info(w: usize, h: usize, crop_y: usize) -> DecodedFrameInfo {
        DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, PixelFormat::Yuv420, PlaneSize::new(w, h).expect("frame size"), PlaneRect::new(0, crop_y, w, h - crop_y).expect("visible rect")).expect("frame info")
    }

    fn placed(luma_y: usize, luma_h: usize, mv_row: i32) -> PlacedInterBlock {
        PlacedInterBlock {
            luma: [0, luma_y, 64, luma_h].map(|v| v as u32),
            chroma_luma: [0, luma_y, 64, luma_h].map(|v| v as u32),
            predict_chroma: true, sub8x8_chroma: false, interintra_chroma: false,
            interintra_edges: [crate::pipeline::reconstruct::IntraEdgeAvailability::new(true, true); 2],
            block: InterBlock {
                ref_frame0: 0, ref_frame1: None, mv: MotionVector { row: mv_row, col: 0 }, mv1: MotionVector { row: 0, col: 0 },
                interp: ReconInterpolationFilter::EightTap, warp_params: [None, None], bawp: BawpSyntax::default(),
                interintra: None, compound_blend: super::super::super::mc::CompoundBlend::default(), optflow_distances: None, residual: None,
            },
        }
    }

    fn pub_rows(frame: DecodedFrameInfo, reference: DecodedFrameInfo, block: &PlacedInterBlock, mv: MotionVector, reach: ListReach) -> Option<u32> {
        let scalings = PlaneScaling::of_reference_planes(reference, frame.coded_luma_size());
        block_published_rows(frame, reference, &scalings, block.motion_compensation_rect(), block.predict_chroma, mv, reach)
    }

    fn prediction_luma_rows(frame: DecodedFrameInfo, reference: DecodedFrameInfo, block: &PlacedInterBlock, mv: MotionVector) -> u32 {
        let (rect, rsz, fsz, mut rows) = (block.motion_compensation_rect(), reference.coded_luma_size(), frame.coded_luma_size(), 0u32);
        for (plane, sx, sy) in mc_planes(frame.pixel_format()) {
            let (px, py, w, h) = rect.plane_rect(plane, sx, sy);
            let sc = derive_plane_scaling(px as i32, py as i32, mv.row, mv.col, sx, sy, rsz.width() as i32, rsz.height() as i32, fsz.width() as i32, fsz.height() as i32)
                .with_reference_storage(reference.storage_luma_size(), sx, sy);
            let last = subpel_last_reference_row(&SubpelPredictParams {
                interp: splot_recon::InterpolationFilter::EightTap, w, h, start_x: sc.start_x, start_y: sc.start_y,
                step_x: sc.step_x, step_y: sc.step_y, first_x: 0, first_y: 0, last_x: sc.last_x, last_y: sc.last_y, bit_depth: frame.bit_depth(),
            });
            rows = rows.max(((last.max(0) as u32).saturating_add(1)) << sy);
        }
        rows
    }

    fn warp_read_luma_rows(block: &PlacedInterBlock, warp_params: [i32; 6]) -> u32 {
        let mut last = 0i64;
        for sy in (0..block.luma_h()).step_by(WARPED_BLOCK_SIZE) {
            for sx in (0..block.luma_w()).step_by(WARPED_BLOCK_SIZE) {
                let (x, y) = ((block.luma_x() + sx + 4) as i64, (block.luma_y() + sy + 4) as i64);
                last = last.max(((i64::from(warp_params[4]) * x + i64::from(warp_params[5]) * y + i64::from(warp_params[1])) >> 16) + 7);
            }
        }
        (last.max(0) as u32).saturating_add(1)
    }
}

test_fns! {
    fn reference_bounds_cover_subpel_crop_bawp_and_padding() {
        let frame = info(FRAME_WIDTH, FRAME_HEIGHT);
        for (luma_y, luma_h, mv_row) in [(64usize, 64usize, 0i32), (64, 64, 80), (0, 8, -160), (1024, 32, 400), (512, 128, 3)] {
            let block = placed(luma_y, luma_h, mv_row);
            assert_eq!(pub_rows(frame, frame, &block, block.block.mv, ListReach::default()), Some(prediction_luma_rows(frame, frame, &block, block.block.mv)), "block at {luma_y}+{luma_h} mv {mv_row}");
        }
        let b64 = placed(64, 64, 0);
        assert_eq!(pub_rows(frame, frame, &b64, b64.block.mv, ListReach::default()), Some(136));
        let cropped = cropped_info(FRAME_WIDTH, FRAME_HEIGHT, 8);
        assert_eq!(pub_rows(frame, cropped, &b64, b64.block.mv, ListReach::default()), Some(136));
        let b_bawp = placed(64, 8, 8 * 40);
        assert_eq!(pub_rows(frame, cropped, &b_bawp, b_bawp.block.mv, ListReach { bawp: 200, ..ListReach::default() }), Some(200));
        let b_down = placed(64, 64, 80);
        assert_eq!(pub_rows(frame, frame, &b_down, b_down.block.mv, ListReach::default()), Some(146));
        let b_clamp = placed(FRAME_HEIGHT - 64, 64, 8 * 4096);
        assert_eq!(pub_rows(frame, frame, &b_clamp, b_clamp.block.mv, ListReach::default()), Some(FRAME_HEIGHT as u32));

        assert_eq!((bawp_reference_luma_rows(64, 64, 0), bawp_reference_luma_rows(64, 8, 0), bawp_reference_luma_rows(64, 64, 8 * 40)), (80, 72, 120));
        assert_eq!(pub_rows(frame, frame, &b64, MotionVector::ZERO, ListReach::default()), pub_rows(frame, frame, &b64, MotionVector::ZERO, ListReach { bawp: bawp_reference_luma_rows(64, 64, 0), ..ListReach::default() }));
        let trans = placed(64, 64, 8 * 40);
        assert!(pub_rows(frame, frame, &trans, trans.block.mv, ListReach { bawp: bawp_reference_luma_rows(64, 64, 8 * 40), ..ListReach::default() }).is_some_and(|rows| rows >= 120));

        let padded = info(480, 270).with_storage_luma_size(PlaneSize::new(480, 272).expect("storage size")).expect("storage bounds");
        assert_eq!(pub_rows(padded, padded, &placed(256, 16, 0), MotionVector::ZERO, ListReach::default()), Some(272));
    }

    fn a_tip_batch_waits_for_its_first_candidate_over_the_whole_rectangle() {
        let frame = info(FRAME_WIDTH, FRAME_HEIGHT);
        let (past, _pw) = RefFrameSlot::<u8>::pending(frame).expect("pending past");
        let (future, _fw) = RefFrameSlot::<u8>::pending(frame).expect("pending future");
        for slot in [&past, &future] {
            slot.progress().expect("progress").begin(&[(0, 568), (568, 582), (582, FRAME_HEIGHT)]).expect("stripe geometry");
            slot.progress().expect("progress").publish(0);
        }
        let references = TipReferencePair { past_ref: 0, future_ref: 1, past_offset: -1, future_offset: 1, ref_offset: 1 };
        let temporal = TemporalMvContext::with_tip_sample(FRAME_HEIGHT.div_ceil(4), FRAME_WIDTH.div_ceil(4), references, 384 / TIP_FIELD_CELL, 0, MotionVector { row: 361, col: 0 }).expect("TIP field");
        let lists = [Some(&past), Some(&future), None, None, None, None, None, None]
            .map(|s| s.map(|s| (s, Some(PlaneScaling::of_reference_planes(s.info(), frame.coded_luma_size())))));
        let gate = RowReferenceGate { lists, settle: PixelReferenceGate { slots: crate::reference::buffer::RefSlots::default() }, frame, temporal: &temporal, tip: Some(references) };
        let mut block = placed(384, 128, 0);
        (block.luma[2], block.chroma_luma[2]) = (128, 128);
        let mut bounds = RowReferenceBounds::default();
        gate.note_tip(&block, TIP_FIELD_CELL, &mut bounds);
        assert_eq!(bounds.needs[1], 582);
    }

    fn warped_reference_bounds_cover_sections_and_reject_scaled() {
        let frame = info(FRAME_WIDTH, FRAME_HEIGHT);
        for (luma_y, luma_h, shift_rows, shear) in [(64usize, 64usize, 0i32, 0i32), (64, 64, 12, 0), (256, 32, -7, 0), (128, 128, 3, 640), (512, 64, 40, -768)] {
            let block = placed(luma_y, luma_h, 0);
            let mut wp = IDENTITY_WARP_PARAMS;
            (wp[1], wp[4]) = (shift_rows << 16, shear);
            let bound = pub_rows(frame, frame, &block, MotionVector::ZERO, ListReach { warp: Some(wp), ..ListReach::default() }).expect("unscaled warp bound");
            let read = warp_read_luma_rows(&block, wp);
            assert!(bound >= read, "block at {luma_y}+{luma_h} shift {shift_rows} shear {shear}: bound {bound} < {read}");
        }
        let half = info(FRAME_WIDTH / 2, FRAME_HEIGHT / 2);
        assert_eq!(pub_rows(frame, half, &placed(64, 64, 0), MotionVector::ZERO, ListReach { warp: Some(IDENTITY_WARP_PARAMS), ..ListReach::default() }), None);
    }
}
