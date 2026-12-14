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
use crate::test_support::{packed, with_auto_backend, yuv420_workspace_with};
use splot_core::headers::frame::{
    CcsoOffsets, CcsoPlaneParams, CdefParams, CdefStrengthSet, CdefStrengthSets,
    FrameRestorationType, GdfParams,
};
use splot_recon::{BitDepth, CurrentFrameWorkspace};
use std::sync::Arc;

fn make_ws<T: ReconSample>(
    w: usize,
    h: usize,
    bd: BitDepth,
    mut s: u32,
) -> CurrentFrameWorkspace<T> {
    let mut ws = yuv420_workspace_with(bd, w, h, T::default());
    let max = bd.max_sample();
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let sz = ws.plane(plane).unwrap().storage_size();
        for y in 0..sz.height() {
            for x in 0..sz.width() {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ws.set_reconstructed_sample(
                    plane,
                    x,
                    y,
                    T::try_from_u16(((s >> 16) as u16) % (max + 1)).unwrap(),
                )
                .unwrap();
            }
        }
    }
    ws
}

fn full_core(tile_rows: &[u32], tile_cols: &[u32], lossless: bool) -> FrameHeaderCore {
    let fx = include_bytes!(
        "../../../../../../tests/conformance/vectors/valid/syn-2frame-lr-switchable-768x256-8bit.ivf"
    );
    let mut core = crate::prediction::inter::test_support::fixture_sequence_and_key_core(fx).1;
    core.deblocking_filter_params = None;
    core.frame_is_intra = Some(true);
    if let Some(t) = core.tile_info.as_mut() {
        (t.tile_cols, t.tile_rows, t.context_update_tile_id) = (
            (tile_cols.len() - 1) as u32,
            (tile_rows.len() - 1) as u32,
            0,
        );
        t.mi_col_starts =
            splot_core::tile::TileStarts::from_iter_checked(tile_cols.iter().copied()).unwrap();
        t.mi_row_starts =
            splot_core::tile::TileStarts::from_iter_checked(tile_rows.iter().copied()).unwrap();
    }
    let cs = |yp, ys, uvp, uvs| CdefStrengthSet {
        y_pri_strength: yp,
        y_sec_strength: ys,
        uv_pri_strength: uvp,
        uv_sec_strength: uvs,
    };
    core.cdef_params = Some(CdefParams {
        cdef_frame_enable: true,
        cdef_damping: Some(5),
        cdef_strengths: Some(2),
        cdef_on_skip_txfm_frame_enable: Some(false),
        strengths: CdefStrengthSets::from_slice(&[cs(7, 2, 5, 1), cs(3, 1, 2, 0)]).unwrap(),
    });
    if let Some(ccso) = core.ccso_params.as_mut() {
        let p = CcsoPlaneParams {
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
        ccso.planes = splot_core::tile::InlineVec::from_iter_checked([p, p, p]).unwrap();
    }
    if let Some(lr) = core.lr_params.as_mut() {
        lr.uses_lr = true;
        let luma = &mut lr.planes[0];
        (
            luma.restoration_type,
            luma.frame_filters_on,
            luma.num_filter_classes,
        ) = (FrameRestorationType::Switchable, true, Some(1));
        if let Some(bank) = luma.frame_filter_bank.as_mut() {
            bank.classes.truncate(1);
            let n = bank.classes[0].coeffs.len().min(4);
            bank.classes[0].coeffs[..n].copy_from_slice(&[16, -24, 32, -16][..n]);
        }
        for p in &mut lr.planes[1..] {
            (
                p.restoration_type,
                p.frame_filters_on,
                p.num_filter_classes,
                p.frame_filter_bank,
            ) = (FrameRestorationType::WienerNonsep, false, None, None);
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
    let (mr, mc) = (h / MI_SIZE, w / MI_SIZE);
    let mut sink = WienerNsLrReconSink::for_final_filtering(ws, w, h, bd);
    let mut recs = FrameFilterRecords {
        bru_modes: bru.map(Arc::new),
        ..Default::default()
    };
    if lossless {
        recs.deblock_blocks.push(DeblockBlock {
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
    for r in 0..mr {
        for c in 0..mc {
            let s = (r + c).is_multiple_of(5);
            recs.tx_skip_records.push(WienerNsLrTxSkipTransformRecord {
                row: r as u16,
                col: c as u16,
                rows: 1,
                cols: 1,
                skip_flag: s,
                empty: s,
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
                let sh = usize::from(plane != 0);
                let ur = sy >> (6 + sh);
                let unit_filter_index = (plane != 0).then(|| {
                    let i = recs.lr_unit_filters.len();
                    let mut coeffs = [0i16; WIENER_NS_CHROMA_COEFFS];
                    (coeffs[0], coeffs[1]) = (5, -3);
                    recs.lr_unit_filters.push(WienerNsLrUnitFilter {
                        plane,
                        unit_row: ur,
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
                recs.lr_source_blocks.push(WienerNsLrSourceBlock {
                    plane,
                    unit_row: ur,
                    unit_col: 0,
                    restoration_type: rtype,
                    x: 0,
                    y: sy >> sh,
                    width: w >> sh,
                    height: (ey - sy) >> sh,
                    tile_mi_row_start: tr0,
                    tile_mi_row_end: tr1,
                    tile_mi_col_end: mc,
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
    sink.set_filter_records(recs);
    sink.set_cdef_grid(Some(
        CdefUnitGrid::new(
            mr.div_ceil(16),
            mc.div_ceil(16),
            vec![0; mr.div_ceil(16) * mc.div_ceil(16)],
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

fn top_left_8x8<T: ReconSample>(samples: &[T], stride: usize) -> Vec<T> {
    (0..8)
        .flat_map(|y| &samples[y * stride..y * stride + 8])
        .copied()
        .collect()
}

#[test]
fn inline_mt_restored_bru_and_lr_block_helpers() {
    let (w, h) = (128, 128);
    let (tr2, tc2) = ([0u32, 16, 32], [0u32, 16, 32]);
    for (across, lossless) in [(false, false), (true, false), (false, true)] {
        let core = Arc::new(full_core(&tr2, &tc2, lossless));
        let (ws_a, ws_b) = (
            make_ws::<u8>(w, h, BitDepth::Eight, 42),
            make_ws::<u8>(w, h, BitDepth::Eight, 42),
        );
        let orig_p = ws_a.plane(PlaneId::Y).unwrap();
        let orig = top_left_8x8(orig_p.samples(), orig_p.stride_samples());
        let sa = populate_sink(ws_a, (w, h), BitDepth::Eight, &core, &tr2, lossless, None);
        let sb = populate_sink(ws_b, (w, h), BitDepth::Eight, &core, &tr2, lossless, None);
        with_auto_backend!(backend => {
            let inline = sa.into_filtered_frame(backend, Arc::clone(&core), across, DeblockQuantDeltas::default(), None).unwrap().0.unwrap();
            let setup = sb.into_owned_filter_setup(Arc::clone(&core), across, None).unwrap();
            let mut fr = OwnedFilterFrontier::start(setup, DeblockQuantDeltas::default(), None).unwrap();
            let mut jobs = Vec::new();
            while let Some(job) = fr.advance(backend).unwrap() { jobs.push(job); }
            assert!(jobs.len() >= 2);
            for job in jobs.into_iter().rev() { job.run(backend).unwrap(); }
            let mt = fr.finish().unwrap().finish(None).0.unwrap().0.unwrap();
            for pl in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                assert_eq!(packed(inline.plane(pl).unwrap()), packed(mt.plane(pl).unwrap()));
            }
            if lossless {
                let py = inline.plane(PlaneId::Y).unwrap();
                assert_eq!(top_left_8x8(py.samples(), py.stride_samples()), orig);
            }
        });
    }

    let tr1 = [0u32, 32];
    let core10 = full_core(&tr1, &tr1, true);
    let deblocked = make_ws::<u16>(w, h, BitDepth::Ten, 7)
        .freeze_in_place_clamped()
        .unwrap();
    let s10 = populate_sink(
        make_ws::<u16>(w, h, BitDepth::Ten, 99),
        (w, h),
        BitDepth::Ten,
        &core10,
        &tr1,
        true,
        None,
    );
    with_auto_backend!(backend => {
        let frame = s10.into_restored_frame(backend, core10, false, &deblocked).unwrap().0.unwrap();
        let (fy, dy) = (frame.plane(PlaneId::Y).unwrap(), deblocked.plane(PlaneId::Y).unwrap());
        assert_eq!(
            top_left_8x8(fy.samples(), fy.stride_samples()),
            top_left_8x8(dy.samples(), dy.stride_samples())
        );
        let seam_core = full_core(&tr2, &tr1, false);
        let run_seam = |deb_seed: u32, ws_seed: u32| {
            let deb = make_ws::<u16>(w, h, BitDepth::Ten, deb_seed)
                .freeze_in_place_clamped()
                .unwrap();
            let mut sink = populate_sink(
                make_ws::<u16>(w, h, BitDepth::Ten, ws_seed),
                (w, h),
                BitDepth::Ten,
                &seam_core,
                &tr2,
                false,
                None,
            );
            for b in &mut sink.filter_records.lr_source_blocks {
                if b.plane != 0
                    && b.tile_mi_row_start > 0
                    && b.luma_stripe_start_y == b.tile_mi_row_start * MI_SIZE
                {
                    b.luma_stripe_start_y -= 8;
                }
            }
            let out = sink
                .into_restored_frame(backend, seam_core.clone(), false, &deb)
                .unwrap()
                .0
                .unwrap();
            packed(out.plane(PlaneId::U).unwrap())
        };
        let (u_a, u_b, u_c) = (run_seam(7, 99), run_seam(555, 99), run_seam(7, 123));
        let (seam, curr) = (32 * 64..36 * 64, 26 * 64..28 * 64);
        assert_eq!(u_a[seam.clone()], u_b[seam.clone()]);
        assert_ne!(u_a[seam], u_c[32 * 64..36 * 64]);
        assert_ne!(u_a[curr.clone()], u_b[curr]);
    });

    let core_bru = Arc::new(full_core(&tr1, &tr1, false));
    let unset = BruModeMap::new(32, 32, 16).unwrap();
    assert!(
        populate_sink(
            make_ws::<u8>(w, h, BitDepth::Eight, 11),
            (w, h),
            BitDepth::Eight,
            &core_bru,
            &tr1,
            false,
            Some(unset)
        )
        .into_owned_filter_setup(Arc::clone(&core_bru), false, None)
        .is_err()
    );
    let active = BruModeMap::new(32, 32, 16).unwrap();
    for sr in 0..2 {
        for sc in 0..2 {
            active.set(sr * 16, sc * 16, u8::from(sc == 0));
        }
    }
    let s_bru = populate_sink(
        make_ws::<u8>(w, h, BitDepth::Eight, 11),
        (w, h),
        BitDepth::Eight,
        &core_bru,
        &tr1,
        false,
        Some(active),
    );
    with_auto_backend!(backend => {
        assert!(s_bru.into_filtered_frame(backend, core_bru, false, DeblockQuantDeltas::default(), None).unwrap().0.is_some());
    });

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
    assert_eq!(
        (
            ends,
            sorted.len(),
            sorted[0].x,
            sorted[1].x,
            sorted[2].plane
        ),
        ([2, 2], 3, 0, 32, 2)
    );
    let clipped = clipped_lr_source_block(&mk(0, 48, 48), 64, 60, 64, 60).unwrap();
    assert_eq!(
        (clipped.width, clipped.height, clipped.luma_end_y),
        (16, 12, 59)
    );
    assert!(clipped_lr_source_block(&mk(0, 64, 0), 64, 60, 64, 60).is_err());
    let mut carry = StripeCarry::<u8>::default();
    carry.clear();
    assert!(StripeFringes::<u8>::default().row(PlaneId::Y, 0).is_none());
    let _ = lr_pipeline_state_error();
}
