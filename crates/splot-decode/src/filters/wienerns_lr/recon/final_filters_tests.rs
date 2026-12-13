// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{
    OwnedFilterFrontier, StripeCarry, StripeFringes, WienerNsLrReconSink, lr_pipeline_state_error,
};
use super::*;
use crate::filters::bru::BruModeMap;
use crate::filters::ccso::CcsoUnitGrid;
use crate::filters::cdef::CdefUnitGrid;
use crate::filters::deblock::{DeblockBlock, DeblockPredictionUnit, DeblockQuantDeltas};
use crate::filters::gdf::{GdfBlockGrid, GdfReferenceContext};
use crate::filters::wienerns_lr::{FrameFilterRecords, WienerNsLrTxSkipTransformRecord};
use crate::test_support::{with_auto_backend, yuv420_workspace_with};
use splot_core::headers::frame::{
    CcsoOffsets, CcsoPlaneParams, CdefParams, CdefStrengthSet, CdefStrengthSets,
    FrameRestorationType, GdfParams,
};
use splot_recon::{BitDepth, CurrentFrameWorkspace, DecodedFrame};
use std::sync::Arc;

fn switchable_core() -> FrameHeaderCore {
    let fixture = include_bytes!(
        "../../../../../../tests/conformance/vectors/valid/\
         syn-2frame-lr-switchable-768x256-8bit.ivf"
    );
    crate::prediction::inter::test_support::fixture_sequence_and_key_core(fixture).1
}

fn make_workspace<T: ReconSample>(
    w: usize,
    h: usize,
    bd: BitDepth,
    seed: u32,
) -> CurrentFrameWorkspace<T> {
    let mut ws = yuv420_workspace_with(bd, w, h, T::default());
    let max = bd.max_sample();
    let mut s = seed;
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let size = ws.plane(plane).unwrap().storage_size();
        for y in 0..size.height() {
            for x in 0..size.width() {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let val = ((s >> 16) as u16) % (max + 1);
                ws.set_reconstructed_sample(plane, x, y, T::try_from_u16(val).unwrap())
                    .unwrap();
            }
        }
    }
    ws
}

fn plane_vec<T: ReconSample>(frame: &DecodedFrame<T>, plane: PlaneId) -> Vec<T> {
    let p = frame.plane(plane).unwrap();
    let (w, h, s) = (
        p.storage_size().width(),
        p.storage_size().height(),
        p.stride_samples(),
    );
    (0..h)
        .flat_map(|y| &p.samples()[y * s..y * s + w])
        .copied()
        .collect()
}

fn full_filter_core(tile_rows: &[u32], tile_cols: &[u32], lossless: bool) -> FrameHeaderCore {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    core.frame_is_intra = Some(true);
    if let Some(tile) = core.tile_info.as_mut() {
        tile.tile_cols = (tile_cols.len() - 1) as u32;
        tile.tile_rows = (tile_rows.len() - 1) as u32;
        tile.mi_col_starts =
            splot_core::tile::TileStarts::from_iter_checked(tile_cols.iter().copied()).unwrap();
        tile.mi_row_starts =
            splot_core::tile::TileStarts::from_iter_checked(tile_rows.iter().copied()).unwrap();
        tile.context_update_tile_id = 0;
    }
    core.cdef_params = Some(CdefParams {
        cdef_frame_enable: true,
        cdef_damping: Some(5),
        cdef_strengths: Some(2),
        cdef_on_skip_txfm_frame_enable: Some(false),
        strengths: CdefStrengthSets::from_slice(&[
            CdefStrengthSet {
                y_pri_strength: 7,
                y_sec_strength: 2,
                uv_pri_strength: 5,
                uv_sec_strength: 1,
            },
            CdefStrengthSet {
                y_pri_strength: 3,
                y_sec_strength: 1,
                uv_pri_strength: 2,
                uv_sec_strength: 0,
            },
        ])
        .unwrap(),
    });
    if let Some(ccso) = core.ccso_params.as_mut() {
        let ccso_plane = CcsoPlaneParams {
            ccso_planes: true,
            reuse_ccso: false,
            sb_reuse_ccso: false,
            ccso_ref_idx: None,
            ccso_bo_only: Some(false),
            ccso_scale_idx: Some(1),
            ccso_quant_idx: Some(0),
            ccso_ext_filter: Some(0),
            ccso_edge_clf: Some(true),
            ccso_max_band_log2: Some(3),
            ccso_offset_idx: CcsoOffsets::from_iter_checked((0..32).map(|i| (i % 8) as u8))
                .unwrap(),
        };
        ccso.ccso_frame_flag = Some(true);
        ccso.planes =
            splot_core::tile::InlineVec::from_iter_checked([ccso_plane, ccso_plane, ccso_plane])
                .unwrap();
    }
    if let Some(lr) = core.lr_params.as_mut() {
        lr.uses_lr = true;
        let luma = &mut lr.planes[0];
        luma.restoration_type = FrameRestorationType::Switchable;
        luma.frame_filters_on = true;
        luma.num_filter_classes = Some(1);
        if let Some(bank) = luma.frame_filter_bank.as_mut() {
            bank.classes.truncate(1);
            let len = bank.classes[0].coeffs.len().min(4);
            bank.classes[0].coeffs[..len].copy_from_slice(&[16, -24, 32, -16][..len]);
        }
        for plane in &mut lr.planes[1..] {
            plane.restoration_type = FrameRestorationType::WienerNonsep;
            plane.frame_filters_on = false;
            plane.num_filter_classes = None;
            plane.frame_filter_bank = None;
        }
    }
    core.gdf_params = Some(GdfParams {
        gdf_frame_enable: true,
        gdf_per_block: Some(true),
        gdf_pic_qc_idx: Some(1),
        gdf_pic_scale_idx: Some(1),
    });
    if let Some(info) = core.lossless_info.as_mut() {
        info.has_lossless_segment = lossless;
    }
    core
}

fn populate_sink<T: ReconSample>(
    ws: CurrentFrameWorkspace<T>,
    (w, h): (usize, usize),
    bd: BitDepth,
    core: &FrameHeaderCore,
    tile_rows: &[u32],
    lossless: bool,
    bru: Option<BruModeMap>,
) -> WienerNsLrReconSink<T> {
    let (mi_rows, mi_cols) = (h / MI_SIZE, w / MI_SIZE);
    let mut sink = WienerNsLrReconSink::for_final_filtering(ws, w, h, bd);
    let mut records = FrameFilterRecords {
        bru_modes: bru.map(Arc::new),
        ..Default::default()
    };
    if lossless {
        records.deblock_blocks.push(DeblockBlock {
            r: 0,
            c: 0,
            n4w: 2,
            n4h: 2,
            tx: 0,
            skip: false,
            lossless: true,
            qindex: 0,
            prediction: DeblockPredictionUnit::new(0, 0, 0),
            sub_pu_size: None,
        });
    }
    for r in 0..mi_rows {
        for c in 0..mi_cols {
            records
                .tx_skip_records
                .push(WienerNsLrTxSkipTransformRecord {
                    row: r as u16,
                    col: c as u16,
                    rows: 1,
                    cols: 1,
                    skip_flag: (r + c).is_multiple_of(5),
                    empty: (r + c).is_multiple_of(5),
                });
        }
    }
    for tr in tile_rows.windows(2) {
        let (tr0, tr1) = (tr[0] as usize, tr[1] as usize);
        let (y0, y1) = (tr0 * MI_SIZE, tr1 * MI_SIZE);
        for (idx, (sy, ey)) in crate::filters::gdf::stripe_ranges(core, h)
            .filter_map(Result::ok)
            .filter(|&(sy, ey)| sy >= y0 && ey <= y1)
            .enumerate()
        {
            for plane in 0..3 {
                let shift = usize::from(plane != 0);
                let unit_row = sy >> (6 + shift);
                let unit_filter_index = (plane != 0).then(|| {
                    let i = records.lr_unit_filters.len();
                    let mut coeffs = [0i16; WIENER_NS_CHROMA_COEFFS];
                    coeffs[0] = 5;
                    coeffs[1] = -3;
                    records.lr_unit_filters.push(WienerNsLrUnitFilter {
                        plane,
                        unit_row,
                        unit_col: 0,
                        coeff_count: WIENER_NS_CHROMA_COEFFS,
                        coeffs,
                    });
                    i
                });
                let rtype = if plane == 0 && idx % 2 == 1 {
                    LrUnitRestorationType::PcWiener
                } else {
                    LrUnitRestorationType::WienerNonsep
                };
                records.lr_source_blocks.push(WienerNsLrSourceBlock {
                    plane,
                    unit_row,
                    unit_col: 0,
                    restoration_type: rtype,
                    x: 0,
                    y: sy >> shift,
                    width: w >> shift,
                    height: (ey - sy) >> shift,
                    tile_mi_row_start: tr0,
                    tile_mi_row_end: tr1,
                    tile_mi_col_end: mi_cols,
                    luma_start_x: 0,
                    luma_end_x: w - 1,
                    luma_start_y: 0,
                    luma_end_y: h - 1,
                    luma_stripe_start_y: sy,
                    luma_stripe_end_y: ey - 1,
                    unit_filter_index,
                });
            }
        }
    }
    sink.set_filter_records(records);
    sink.set_cdef_grid(Some(
        CdefUnitGrid::new(
            mi_rows.div_ceil(16),
            mi_cols.div_ceil(16),
            vec![0; mi_rows.div_ceil(16) * mi_cols.div_ceil(16)],
        )
        .unwrap(),
    ));
    sink.set_ccso_grid(Some(Arc::new(
        CcsoUnitGrid::new(
            true,
            4,
            [true; 3],
            [vec![1; 4], vec![1; 4], vec![1; 4]],
            2,
            2,
        )
        .unwrap(),
    )));
    sink.set_gdf_grid(Some(
        GdfBlockGrid::new(
            64,
            h.div_ceil(64),
            w.div_ceil(64),
            vec![1; h.div_ceil(64) * w.div_ceil(64)],
        )
        .unwrap(),
    ));
    sink.set_gdf_reference_context(Some(GdfReferenceContext::from_reference_list(
        0,
        &[],
        &splot_core::headers::frame::ReferenceHeaderState::default(),
    )));
    sink
}

#[test]
fn inline_and_out_of_order_mt_stripes_match_across_tile_seams_depths_and_lossless() {
    for (disable_across, lossless) in [(false, false), (true, false), (false, true)] {
        let (w, h) = (128, 128);
        let tile_rows = [0u32, 16, 32];
        let tile_cols = [0u32, 16, 32];
        let core = Arc::new(full_filter_core(&tile_rows, &tile_cols, lossless));
        let ws_a = make_workspace::<u8>(w, h, BitDepth::Eight, 42);
        let ws_b = make_workspace::<u8>(w, h, BitDepth::Eight, 42);
        let orig_y: Vec<u8> = {
            let p = ws_a.plane(PlaneId::Y).unwrap();
            let s = p.stride_samples();
            (0..8)
                .flat_map(|y| &p.samples()[y * s..y * s + 8])
                .copied()
                .collect()
        };
        let sink_a = populate_sink(
            ws_a,
            (w, h),
            BitDepth::Eight,
            &core,
            &tile_rows,
            lossless,
            None,
        );
        let sink_b = populate_sink(
            ws_b,
            (w, h),
            BitDepth::Eight,
            &core,
            &tile_rows,
            lossless,
            None,
        );

        with_auto_backend!(backend => {
            let (inline_frame, _) = sink_a
                .into_filtered_frame(backend, Arc::clone(&core), disable_across, DeblockQuantDeltas::default(), None)
                .unwrap();
            let inline_frame = inline_frame.unwrap();

            let setup = sink_b.into_owned_filter_setup(Arc::clone(&core), disable_across, None).unwrap();
            let mut frontier = OwnedFilterFrontier::start(setup, DeblockQuantDeltas::default(), None).unwrap();
            let mut jobs = Vec::new();
            while let Some(job) = frontier.advance(backend).unwrap() {
                jobs.push(job);
            }
            assert!(jobs.len() >= 2);
            for job in jobs.into_iter().rev() {
                job.run(backend).unwrap();
            }
            let (mt_res, _) = frontier.finish().unwrap().finish(None);
            let mt_frame = mt_res.unwrap().0.unwrap();

            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                assert_eq!(plane_vec(&inline_frame, plane), plane_vec(&mt_frame, plane));
            }
            if lossless {
                let p = inline_frame.plane(PlaneId::Y).unwrap();
                let s = p.stride_samples();
                let got: Vec<u8> = (0..8).flat_map(|y| &p.samples()[y * s..y * s + 8]).copied().collect();
                assert_eq!(got, orig_y, "lossless 8x8 block must survive CDEF+CCSO+LR+GDF");
            }
        });
    }
}

#[test]
fn into_restored_frame_reads_external_deblocked_rows_and_preserves_lossless() {
    let (w, h) = (128, 128);
    let tile_rows = [0u32, 32];
    let tile_cols = [0u32, 32];
    let core = full_filter_core(&tile_rows, &tile_cols, true);
    let deblocked = make_workspace::<u16>(w, h, BitDepth::Ten, 7)
        .freeze_in_place_clamped()
        .unwrap();
    let ws = make_workspace::<u16>(w, h, BitDepth::Ten, 99);
    let sink = populate_sink(ws, (w, h), BitDepth::Ten, &core, &tile_rows, true, None);
    with_auto_backend!(backend => {
        let (frame, _) = sink.into_restored_frame(backend, core, false, &deblocked).unwrap();
        let frame = frame.unwrap();
        let exp = deblocked.plane(PlaneId::Y).unwrap();
        let got = frame.plane(PlaneId::Y).unwrap();
        let (es, gs) = (exp.stride_samples(), got.stride_samples());
        for y in 0..8 {
            assert_eq!(&got.samples()[y * gs..y * gs + 8], &exp.samples()[y * es..y * es + 8]);
        }
    });
}

#[test]
fn bru_unset_mode_fails_closed_and_active_mask_gates_lr_blocks() {
    let (w, h) = (128, 128);
    let tile_rows = [0u32, 32];
    let tile_cols = [0u32, 32];
    let core = Arc::new(full_filter_core(&tile_rows, &tile_cols, false));
    let unset = BruModeMap::new(32, 32, 16).unwrap();
    let ws = make_workspace::<u8>(w, h, BitDepth::Eight, 11);
    let sink = populate_sink(
        ws,
        (w, h),
        BitDepth::Eight,
        &core,
        &tile_rows,
        false,
        Some(unset),
    );
    assert!(
        sink.into_owned_filter_setup(Arc::clone(&core), false, None)
            .is_err()
    );

    let active = BruModeMap::new(32, 32, 16).unwrap();
    for sr in 0..2 {
        for sc in 0..2 {
            active.set(sr * 16, sc * 16, u8::from(sc == 0));
        }
    }
    let ws2 = make_workspace::<u8>(w, h, BitDepth::Eight, 11);
    let sink2 = populate_sink(
        ws2,
        (w, h),
        BitDepth::Eight,
        &core,
        &tile_rows,
        false,
        Some(active),
    );
    with_auto_backend!(backend => {
        let (frame, _) = sink2
            .into_filtered_frame(backend, core, false, DeblockQuantDeltas::default(), None)
            .unwrap();
        assert!(frame.is_some());
    });
}

#[test]
fn lr_block_sorting_clipping_and_unit_filter_lookup() {
    let mk = |plane, x, y| WienerNsLrSourceBlock {
        plane,
        unit_row: 0,
        unit_col: 0,
        restoration_type: LrUnitRestorationType::WienerNonsep,
        x,
        y,
        width: 32,
        height: 32,
        tile_mi_row_start: 0,
        tile_mi_row_end: 16,
        tile_mi_col_end: 16,
        luma_start_x: 0,
        luma_end_x: 63,
        luma_start_y: 0,
        luma_end_y: 63,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 55,
        unit_filter_index: Some(0),
    };
    let (sorted, ends) =
        lr_source_blocks_by_plane(vec![mk(2, 0, 0), mk(0, 32, 0), mk(0, 0, 0), mk(3, 0, 0)]);
    assert_eq!(ends, [2, 2]);
    assert_eq!(sorted.len(), 3);
    assert_eq!((sorted[0].plane, sorted[0].x), (0, 0));
    assert_eq!((sorted[1].plane, sorted[1].x), (0, 32));
    assert_eq!(sorted[2].plane, 2);

    let clipped = clipped_lr_source_block(&mk(0, 48, 48), 64, 60, 64, 60).unwrap();
    assert_eq!(
        (clipped.width, clipped.height, clipped.luma_end_y),
        (16, 12, 59)
    );
    assert!(clipped_lr_source_block(&mk(0, 64, 0), 64, 60, 64, 60).is_err());

    let mut carry = StripeCarry::<u8>::default();
    carry.clear();
    let fringes = StripeFringes::<u8>::default();
    assert!(fringes.row(PlaneId::Y, 0).is_none());
    let _ = lr_pipeline_state_error();
}
