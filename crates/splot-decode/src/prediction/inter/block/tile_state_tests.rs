// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter tile-state construction and error-taxonomy tests.

use super::*;
use crate::bitstream::tile_payload::{
    LrUnitRestorationType, TileTraversalStorage, WienerNsLrSourceBlock, WienerNsLrUnitFilter,
};
use crate::prediction::inter::find_mv_stack::{self, MvBlockContext};

type TestResult = core::result::Result<(), Box<dyn std::error::Error>>;
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $(-> $r:ty)? $b:block)*) => { $(#[test] fn $n() $(-> $r)? $b)* }; }

helpers! {
    fn assert_invalid_tile_state(err: &crate::DecodeError) {
        assert!(matches!(err, crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileConstructionState }));
    }
    fn alloc_err() -> std::collections::TryReserveError { Vec::<u8>::new().try_reserve_exact(usize::MAX).unwrap_err() }
    fn assert_ws_alloc(err: &crate::DecodeError, exp: &'static str) {
        assert!(matches!(err, crate::DecodeError::Reconstruction { source: splot_recon::ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context } } if *context == exp));
    }
    fn lr_block(unit_filter_index: Option<u32>, x: u16) -> WienerNsLrSourceBlock {
        WienerNsLrSourceBlock {
            restoration_type: LrUnitRestorationType::WienerNonsep, plane: 0, unit_row: 0, unit_col: x, unit_filter_index,
            tile_mi_row_start: 0, tile_mi_row_end: 1, tile_mi_col_end: 4, x: x.into(), y: 0, width: 1, height: 1,
            luma_start_x: x, luma_end_x: x, luma_start_y: 0, luma_end_y: 0, luma_stripe_start_y: 0, luma_stripe_end_y: 0,
        }
    }
    fn lr_filter(unit_col: usize) -> WienerNsLrUnitFilter {
        WienerNsLrUnitFilter { plane: 0, unit_row: 0, unit_col, coeff_count: 18, coeffs: [0; 18] }
    }
    fn surface_storage(s: &mut splot_recon::OwnedFrameRect<u8>) -> *const u8 {
        let rect = s.luma_rect();
        splot_recon::CurrentFrameSurface::OwnedRect(s).rect_rows(PlaneId::Y, rect).unwrap().next().unwrap().as_ptr()
    }
    fn check_shared_surfaces(info: splot_recon::DecodedFrameInfo, spares_r: &[splot_recon::PlaneRect], rects: &[splot_recon::PlaneRect]) -> splot_recon::Result<()> {
        let (kernels, spares, mut storage) = (splot_recon::KernelSelection::default(), InterReconScratchPool::new(1), Vec::new());
        for &r in spares_r {
            let mut s = splot_recon::OwnedFrameRect::new(info, kernels, r, 0)?;
            storage.push(surface_storage(&mut s));
            spares.shared.lock().push(s);
        }
        for &r in rects {
            let mut s = spares.take_surface(0, info, kernels, r)?;
            assert_eq!(s.luma_rect(), r);
            let addr = surface_storage(&mut s);
            let idx = storage.iter().position(|&p| p == addr).expect("reused surface");
            storage.swap_remove(idx);
        }
        assert!(storage.is_empty() && spares.free_len() == 0);
        Ok(())
    }
}

test_fns! {
    fn superblock_tile_unit_capacity_is_exact_at_frame_and_raster_edges() {
        const MAX_MI: usize = (1 << 16) / 4;
        assert_eq!(tile_unit_capacity(&(0..MAX_MI), &(0..MAX_MI), MAX_MI, MAX_MI, 16), 1_048_577);
        assert_eq!(tile_unit_capacity(&(0..4), &(0..34), 4, 34, 32), 3);
        assert_eq!(tile_unit_capacity(&(MAX_MI - 1..MAX_MI + 32), &(MAX_MI - 1..MAX_MI + 32), MAX_MI, MAX_MI, 64), 2);
    }

    fn superblock_surfaces_follow_raster_order_and_clip_the_frame_edge() -> TestResult {
        let ws = crate::test_support::yuv420_workspace(129, 16, 0);
        let bounds = luma_rect(&(0..4), &(0..34), ws.info().storage_luma_size())?;
        assert_eq!([superblock_luma_rect(bounds, [0, 0], 32)?, superblock_luma_rect(bounds, [0, 32], 32)?], [splot_recon::PlaneRect::new(0, 0, 128, 16)?, splot_recon::PlaneRect::new(128, 0, 1, 16)?]);
        Ok(())
    }

    fn tile_constructors_errors_lr_rebase_surfaces_and_resolve_reset() -> TestResult {
        for r in [0..0, 0..usize::MAX] {
            assert_invalid_tile_state(&inter_tile_coeff_context_error(&TileCoeffContextState::new_for_tile_chroma(r, 0..1, ChromaFormatIdc::Yuv444).unwrap_err()));
        }
        for (rr, rc) in [(1..1, 0..1), (0..usize::MAX, 0..2)] {
            assert_invalid_tile_state(&inter_tile_segment_id_error(&TileSegmentIdState::new_for_tile(rr, rc).unwrap_err()));
        }
        for e in [
            TileBlockDecodedState::new(0, 1, 1, 16, 16, 16).unwrap_err(),
            TileBlockDecodedState::new(3, 1, 1, 0, 16, 16).unwrap_err(),
            TileBlockDecodedState::new(3, 1, 1, usize::MAX, 16, 16).unwrap_err(),
            TileBlockDecodedState::new(3, usize::BITS as usize, 1, 16, 16, 16).unwrap_err(),
            TileBlockDecodedState::new(3, 1, usize::BITS as usize, 16, 16, 16).unwrap_err(),
        ] { assert_invalid_tile_state(&inter_tile_block_decoded_error(&e)); }
        assert!(TileCoeffContextState::new_for_tile_chroma(7..8, 9..10, ChromaFormatIdc::Yuv420).is_ok());
        assert!(TileSegmentIdState::new_for_tile(7..8, 9..10).is_ok() && NeighbourMvGrid::new_for_tile(7..8, 9..10).is_ok());
        assert!(TileBlockDecodedState::new(1, 1, 1, 1, 1, 1).is_ok() && TileBlockDecodedState::new(3, 1, 1, 32, 32, 32).is_ok());
        for e in [TileGridConstructionError::EmptyDimensions, TileGridConstructionError::ReversedDimensions, TileGridConstructionError::AreaOverflow] {
            assert_invalid_tile_state(&inter_tile_grid_error(&e, "unused"));
        }
        for ctx in ["inter parser MV grid", "inter admission MV grid"] { assert_ws_alloc(&inter_tile_grid_error(&TileGridConstructionError::Allocation, ctx), ctx); }
        assert_ws_alloc(&inter_tile_coeff_context_error(&TileCoeffStateError::Allocation(alloc_err())), "inter coefficient context state");
        assert_ws_alloc(&inter_tile_segment_id_error(&TileSegmentIdStateError::Allocation { source: alloc_err() }), "inter segment id state");

        let mut tile = TileTraversalStorage { active_source_blocks: vec![lr_block(Some(0), 0)], unit_filters: vec![lr_filter(0)], ..Default::default() };
        let first = (tile.active_source_blocks.as_ptr(), tile.unit_filters.as_ptr());
        let mut frame = crate::filters::wienerns_lr::FrameFilterRecords::default();
        append_lr_records(&mut frame, &mut tile).unwrap();
        assert_eq!((frame.lr_source_blocks.as_ptr(), frame.lr_unit_filters.as_ptr()), first);
        tile.active_source_blocks.extend([lr_block(None, 1), lr_block(Some(0), 2), lr_block(Some(1), 3)]);
        tile.unit_filters.extend([lr_filter(1), lr_filter(2)]);
        append_lr_records(&mut frame, &mut tile).unwrap();
        tile.active_source_blocks.push(lr_block(Some(0), 4));
        tile.unit_filters.push(lr_filter(3));
        append_lr_records(&mut frame, &mut tile).unwrap();
        assert_eq!(frame.lr_source_blocks.iter().map(|b| b.unit_filter_index).collect::<Vec<_>>(), [Some(0), None, Some(1), Some(2), Some(3)]);
        assert_eq!(frame.lr_unit_filters.iter().map(|f| f.unit_col).collect::<Vec<_>>(), [0, 1, 2, 3]);

        let mut f2 = crate::filters::wienerns_lr::FrameFilterRecords::default();
        f2.lr_source_blocks.push(lr_block(Some(0), 0));
        f2.lr_unit_filters.push(lr_filter(0));
        let (eb, ef) = (f2.lr_source_blocks.clone(), f2.lr_unit_filters.clone());
        let mut t2 = TileTraversalStorage { active_source_blocks: vec![lr_block(Some(0), 1), lr_block(Some(1), 2)], unit_filters: vec![lr_filter(1)], ..Default::default() };
        let (sb, sf) = (t2.active_source_blocks.clone(), t2.unit_filters.clone());
        let err = append_lr_records(&mut f2, &mut t2).unwrap_err();
        assert_eq!((t2.active_source_blocks, t2.unit_filters, f2.lr_source_blocks, f2.lr_unit_filters), (sb, sf, eb, ef));
        assert!(matches!(err, crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState }));
        assert!(crate::DecodeDiagnosticReport::from_decode_error(&err).is_none());

        let r16 = [splot_recon::PlaneRect::new(0, 0, 128, 16)?, splot_recon::PlaneRect::new(128, 0, 128, 16)?];
        check_shared_surfaces(crate::test_support::yuv420_workspace(256, 16, 0).info(), &r16, &r16)?;
        let info32 = crate::test_support::yuv420_workspace(256, 32, 0).info();
        let stale = [splot_recon::PlaneRect::new(0, 16, 128, 16)?, splot_recon::PlaneRect::new(128, 16, 128, 16)?];
        check_shared_surfaces(info32, &stale, &r16)?;
        let eq_r = [splot_recon::PlaneRect::new(0, 0, 128, 32)?, splot_recon::PlaneRect::new(128, 0, 128, 32)?];
        let (pool, kernels) = (InterReconScratchPool::<u8>::new(1), splot_recon::KernelSelection::default());
        let mut s0 = pool.take_surface(0, info32, kernels, eq_r[0])?;
        let ptr = surface_storage(&mut s0);
        pool.give_surface(s0, 0);
        assert_eq!(pool.free_len(), 1);
        let mut s1 = pool.take_surface(0, info32, kernels, eq_r[1])?;
        assert_eq!((s1.luma_rect(), surface_storage(&mut s1), pool.free_len()), (eq_r[1], ptr, 0));

        let (mut seq, core) = crate::test_support::minimal_intra_sequence_and_core();
        seq.inter.as_mut().unwrap().enable_refmvbank = true;
        let mut res = TileResolveState::default();
        res.reset_for_tile(&seq, &core, 0..16, 0..16, 16);
        let bank = res.ref_mv_bank.as_mut().unwrap();
        let ref0_mv = MotionVector { row: 16, col: -8 };
        bank.update_for_block(0, None, ref0_mv, None, crate::prediction::inter::mc::CWP_EQUAL, 0, 0, 8, 8, 16);
        assert_eq!(bank.intrabc_candidates().len(), 0);
        bank.update_for_block(crate::prediction::inter::find_mv_stack::INTRABC_REF_FRAME, None, MotionVector { row: 24, col: 32 }, None, crate::prediction::inter::mc::CWP_EQUAL, 0, 8, 8, 8, 16);
        assert_eq!(bank.intrabc_candidates().len(), 1);
        let grid = NeighbourMvGrid::new_for_tile(0..16, 0..16).unwrap();
        let pb = MvBlockContext { mi_row: 0, mi_col: 0, bw4: 8, bh4: 8, sb_h4: 16, ref_frame0: 0, ref_frame1: None, mi_rows: 16, mi_cols: 16 };
        let wm = [65_536, 1024, -1024, 65_536, 4, -8];
        res.warp_param_bank.update(0, wm);
        let lookup = |r: &TileResolveState| find_mv_stack::find_mv_stack(&grid, &pb, MotionVector::ZERO, r.ref_mv_bank.as_ref().map(|b| (b, 8)), &r.warp_param_bank, false, splot_core::headers::sequence::DrlReorder::Disabled, false);
        assert!(lookup(&res).candidates().any(|mv| mv == ref0_mv));
        assert_eq!(res.warp_param_bank.find_candidate(&grid, &pb, splot_recon::IDENTITY_WARP_PARAMS, 0), wm);
        res.reset_for_tile(&seq, &core, 16..32, 0..16, 16);
        assert!(!lookup(&res).candidates().any(|mv| mv == ref0_mv) && res.ref_mv_bank.as_ref().unwrap().intrabc_candidates().is_empty());
        assert_eq!(res.warp_param_bank.find_candidate(&grid, &pb, splot_recon::IDENTITY_WARP_PARAMS, 0), splot_recon::IDENTITY_WARP_PARAMS);
        seq.inter.as_mut().unwrap().enable_refmvbank = false;
        res.reset_for_tile(&seq, &core, 0..16, 0..16, 16);
        assert!(res.ref_mv_bank.is_none());
        seq.inter.as_mut().unwrap().enable_refmvbank = true;
        res.reset_for_tile(&seq, &core, 0..16, 0..16, 16);
        assert!(res.ref_mv_bank.as_ref().unwrap().intrabc_candidates().is_empty());
        Ok(())
    }
}
