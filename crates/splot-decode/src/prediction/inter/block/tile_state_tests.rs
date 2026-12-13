// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter tile-state construction and error-taxonomy tests.

use super::*;
use crate::bitstream::tile_payload::{
    LrUnitRestorationType, TileTraversalStorage, WienerNsLrSourceBlock, WienerNsLrUnitFilter,
};

fn assert_invalid_tile_state(error: &crate::DecodeError) {
    assert!(matches!(
        error,
        crate::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidInterTileConstructionState
        }
    ));
}

fn allocation_error() -> std::collections::TryReserveError {
    Vec::<u8>::new().try_reserve_exact(usize::MAX).unwrap_err()
}

fn assert_workspace_allocation(error: &crate::DecodeError, expected_context: &'static str) {
    assert!(matches!(
        error,
        crate::DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: PlaneId::Y,
                context,
            },
        } if *context == expected_context
    ));
}

fn lr_source_block(unit_filter_index: Option<usize>, x: usize) -> WienerNsLrSourceBlock {
    WienerNsLrSourceBlock {
        restoration_type: LrUnitRestorationType::WienerNonsep,
        plane: 0,
        unit_row: 0,
        unit_col: x,
        unit_filter_index,
        tile_mi_row_start: 0,
        tile_mi_row_end: 1,
        tile_mi_col_end: 4,
        x,
        y: 0,
        width: 1,
        height: 1,
        luma_start_x: x,
        luma_end_x: x,
        luma_start_y: 0,
        luma_end_y: 0,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 0,
    }
}

fn lr_unit_filter(unit_col: usize) -> WienerNsLrUnitFilter {
    WienerNsLrUnitFilter {
        plane: 0,
        unit_row: 0,
        unit_col,
        coeff_count: 18,
        coeffs: [0; 18],
    }
}

#[test]
fn inter_tile_constructor_state_errors_use_typed_header_failure() {
    let coeff_empty =
        TileCoeffContextState::new_for_tile_chroma(0..0, 0..1, ChromaFormatIdc::Yuv444)
            .unwrap_err();
    assert_invalid_tile_state(&inter_tile_coeff_context_error(&coeff_empty));

    let coeff_overflow =
        TileCoeffContextState::new_for_tile_chroma(0..usize::MAX, 0..1, ChromaFormatIdc::Yuv444)
            .unwrap_err();
    assert_invalid_tile_state(&inter_tile_coeff_context_error(&coeff_overflow));

    let segment_empty = TileSegmentIdState::new_for_tile(1..1, 0..1).unwrap_err();
    assert_invalid_tile_state(&inter_tile_segment_id_error(&segment_empty));

    let segment_overflow = TileSegmentIdState::new_for_tile(0..usize::MAX, 0..2).unwrap_err();
    assert_invalid_tile_state(&inter_tile_segment_id_error(&segment_overflow));

    for error in [
        TileBlockDecodedState::new(0, 1, 1, 16, 16, 16).unwrap_err(),
        TileBlockDecodedState::new(3, 1, 1, 0, 16, 16).unwrap_err(),
        TileBlockDecodedState::new(3, 1, 1, usize::MAX, 16, 16).unwrap_err(),
        TileBlockDecodedState::new(3, usize::BITS as usize, 1, 16, 16, 16).unwrap_err(),
        TileBlockDecodedState::new(3, 1, usize::BITS as usize, 16, 16, 16).unwrap_err(),
    ] {
        assert_invalid_tile_state(&inter_tile_block_decoded_error(&error));
    }
}

#[test]
fn inter_tile_constructors_accept_nonempty_boundary_geometry() {
    assert!(
        TileCoeffContextState::new_for_tile_chroma(7..8, 9..10, ChromaFormatIdc::Yuv420).is_ok()
    );
    assert!(TileSegmentIdState::new_for_tile(7..8, 9..10).is_ok());
    assert!(TileBlockDecodedState::new(1, 1, 1, 1, 1, 1).is_ok());
    assert!(TileBlockDecodedState::new(3, 1, 1, 32, 32, 32).is_ok());
    assert!(NeighbourMvGrid::new_for_tile(7..8, 9..10).is_ok());
}

#[test]
fn inter_tile_grid_mapper_exhaustively_separates_state_from_allocation() {
    for error in [
        TileGridConstructionError::EmptyDimensions,
        TileGridConstructionError::ReversedDimensions,
        TileGridConstructionError::AreaOverflow,
    ] {
        assert_invalid_tile_state(&inter_tile_grid_error(&error, "unused"));
    }

    for context in ["inter parser MV grid", "inter admission MV grid"] {
        assert_workspace_allocation(
            &inter_tile_grid_error(&TileGridConstructionError::Allocation, context),
            context,
        );
    }
}

#[test]
fn inter_tile_constructor_allocation_errors_stay_reconstruction_failures() {
    assert_workspace_allocation(
        &inter_tile_coeff_context_error(&TileCoeffStateError::Allocation(allocation_error())),
        "inter coefficient context state",
    );
    assert_workspace_allocation(
        &inter_tile_segment_id_error(&TileSegmentIdStateError::Allocation {
            source: allocation_error(),
        }),
        "inter segment id state",
    );
}

#[test]
fn loop_restoration_records_rebase_each_tile_once_in_append_order() {
    let mut tile = TileTraversalStorage {
        active_source_blocks: vec![lr_source_block(Some(0), 0)],
        unit_filters: vec![lr_unit_filter(0)],
    };
    let first = (
        tile.active_source_blocks.as_ptr(),
        tile.unit_filters.as_ptr(),
    );
    let mut frame = crate::filters::wienerns_lr::FrameFilterRecords::default();
    append_lr_records(&mut frame, &mut tile).unwrap();
    assert_eq!(
        (
            frame.lr_source_blocks.as_ptr(),
            frame.lr_unit_filters.as_ptr()
        ),
        first
    );
    tile.active_source_blocks.extend([
        lr_source_block(None, 1),
        lr_source_block(Some(0), 2),
        lr_source_block(Some(1), 3),
    ]);
    tile.unit_filters
        .extend([lr_unit_filter(1), lr_unit_filter(2)]);
    append_lr_records(&mut frame, &mut tile).unwrap();
    tile.active_source_blocks.push(lr_source_block(Some(0), 4));
    tile.unit_filters.push(lr_unit_filter(3));
    append_lr_records(&mut frame, &mut tile).unwrap();

    assert_eq!(
        frame
            .lr_source_blocks
            .iter()
            .map(|block| block.unit_filter_index)
            .collect::<Vec<_>>(),
        [Some(0), None, Some(1), Some(2), Some(3)]
    );
    assert_eq!(
        frame
            .lr_unit_filters
            .iter()
            .map(|filter| filter.unit_col)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
}

#[test]
fn invalid_loop_restoration_index_is_typed_and_fail_atomic() {
    let mut frame = crate::filters::wienerns_lr::FrameFilterRecords::default();
    frame.lr_source_blocks.push(lr_source_block(Some(0), 0));
    frame.lr_unit_filters.push(lr_unit_filter(0));
    let expected_blocks = frame.lr_source_blocks.clone();
    let expected_filters = frame.lr_unit_filters.clone();
    let mut tile = TileTraversalStorage {
        active_source_blocks: vec![lr_source_block(Some(0), 1), lr_source_block(Some(1), 2)],
        unit_filters: vec![lr_unit_filter(1)],
    };
    let source_blocks = tile.active_source_blocks.clone();
    let unit_filters = tile.unit_filters.clone();
    let error = append_lr_records(&mut frame, &mut tile).unwrap_err();
    assert_eq!(tile.active_source_blocks, source_blocks);
    assert_eq!(tile.unit_filters, unit_filters);
    assert!(matches!(
        error,
        crate::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState
        }
    ));
    assert_eq!(frame.lr_source_blocks, expected_blocks);
    assert_eq!(frame.lr_unit_filters, expected_filters);
    assert!(crate::DecodeDiagnosticReport::from_decode_error(&error).is_none());
}

#[test]
fn superblock_tile_unit_capacity_is_exact_at_frame_and_raster_edges() {
    const MAX_MI_DIMENSION: usize = (1 << 16) / 4;

    assert_eq!(
        tile_unit_capacity(
            &(0..MAX_MI_DIMENSION),
            &(0..MAX_MI_DIMENSION),
            MAX_MI_DIMENSION,
            MAX_MI_DIMENSION,
            16,
        ),
        1_048_577
    );
    assert_eq!(
        tile_unit_capacity(&(0..4), &(0..34), 4, 34, 32),
        3,
        "two effective 128x128 roots plus the terminal unit"
    );
    assert_eq!(
        tile_unit_capacity(
            &(MAX_MI_DIMENSION - 1..MAX_MI_DIMENSION + 32),
            &(MAX_MI_DIMENSION - 1..MAX_MI_DIMENSION + 32),
            MAX_MI_DIMENSION,
            MAX_MI_DIMENSION,
            64,
        ),
        2,
        "a clipped bottom-right edge still contributes one root and one terminal"
    );
}

#[test]
fn superblock_surfaces_follow_raster_order_and_clip_the_frame_edge()
-> core::result::Result<(), Box<dyn std::error::Error>> {
    let workspace = crate::test_support::yuv420_workspace(129, 16, 0);
    let bounds = luma_rect(&(0..4), &(0..34), workspace.info().storage_luma_size())?;
    let rects = [
        superblock_luma_rect(bounds, [0, 0], 32)?,
        superblock_luma_rect(bounds, [0, 32], 32)?,
    ];

    assert_eq!(
        rects,
        [
            splot_recon::PlaneRect::new(0, 0, 128, 16)?,
            splot_recon::PlaneRect::new(128, 0, 1, 16)?,
        ]
    );
    Ok(())
}

fn surface_storage(surface: &mut splot_recon::OwnedFrameRect<u8>) -> *const u8 {
    let rect = surface.luma_rect();
    splot_recon::CurrentFrameSurface::OwnedRect(surface)
        .rect_rows(PlaneId::Y, rect)
        .unwrap()
        .next()
        .unwrap()
        .as_ptr()
}

fn check_shared_surfaces(
    info: splot_recon::DecodedFrameInfo,
    spare_rects: &[splot_recon::PlaneRect],
    rects: &[splot_recon::PlaneRect],
) -> splot_recon::Result<()> {
    let kernels = splot_recon::KernelSelection::default();
    let spares = InterReconScratchPool::new(1);
    let mut storage = Vec::new();
    for &rect in spare_rects {
        let mut surface = splot_recon::OwnedFrameRect::new(info, kernels, rect, 0)?;
        storage.push(surface_storage(&mut surface));
        spares.shared.lock().push(surface);
    }
    for &rect in rects {
        let mut surface = spares.take_surface(0, info, kernels, rect)?;
        assert_eq!(surface.luma_rect(), rect);
        let address = surface_storage(&mut surface);
        let index = storage
            .iter()
            .position(|&ptr| ptr == address)
            .expect("reused surface");
        storage.swap_remove(index);
    }
    assert!(storage.is_empty());
    assert_eq!(spares.free_len(), 0);
    Ok(())
}

#[test]
fn workers_reuse_all_shared_surfaces_in_raster_order()
-> core::result::Result<(), Box<dyn std::error::Error>> {
    let workspace = crate::test_support::yuv420_workspace(256, 16, 0);
    let info = workspace.info();
    let rects = [
        splot_recon::PlaneRect::new(0, 0, 128, 16)?,
        splot_recon::PlaneRect::new(128, 0, 128, 16)?,
    ];
    check_shared_surfaces(info, &rects, &rects)?;
    Ok(())
}

#[test]
fn a_returned_surface_is_retargeted_rather_than_reallocated()
-> core::result::Result<(), Box<dyn std::error::Error>> {
    let workspace = crate::test_support::yuv420_workspace(256, 32, 0);
    let info = workspace.info();
    let equal_sized = [
        splot_recon::PlaneRect::new(0, 0, 128, 32)?,
        splot_recon::PlaneRect::new(128, 0, 128, 32)?,
    ];

    let source = InterReconScratchPool::<u8>::new(1);
    let kernels = splot_recon::KernelSelection::default();
    let mut first = source.take_surface(0, info, kernels, equal_sized[0])?;
    assert_eq!(first.luma_rect(), equal_sized[0]);
    let storage = surface_storage(&mut first);
    source.give_surface(first, 0);
    assert_eq!(source.free_len(), 1);

    let mut second = source.take_surface(0, info, kernels, equal_sized[1])?;

    assert_eq!(second.luma_rect(), equal_sized[1]);
    assert_eq!(surface_storage(&mut second), storage);
    assert_eq!(
        source.free_len(),
        0,
        "the returned surface must be retargeted and reused, not left behind"
    );
    Ok(())
}

#[test]
fn a_stale_recycled_surface_layout_is_laid_out_over()
-> core::result::Result<(), Box<dyn std::error::Error>> {
    let workspace = crate::test_support::yuv420_workspace(256, 32, 0);
    let info = workspace.info();
    let rects = [
        splot_recon::PlaneRect::new(0, 0, 128, 16)?,
        splot_recon::PlaneRect::new(128, 0, 128, 16)?,
    ];
    let stale_rects = [
        splot_recon::PlaneRect::new(0, 16, 128, 16)?,
        splot_recon::PlaneRect::new(128, 16, 128, 16)?,
    ];
    check_shared_surfaces(info, &stale_rects, &rects)?;
    Ok(())
}

#[test]
fn tile_resolve_state_reset_clears_banks_and_tracks_refmvbank_toggling() {
    use crate::prediction::inter::find_mv_stack::{self, MvBlockContext};
    use crate::prediction::inter::mc::CWP_EQUAL;

    let (mut sequence, core) = crate::test_support::minimal_intra_sequence_and_core();
    sequence.inter.as_mut().unwrap().enable_refmvbank = true;

    let mut resolve = TileResolveState::default();
    resolve.reset_for_tile(&sequence, &core, 0..16, 0..16, 16);
    let bank = resolve.ref_mv_bank.as_mut().unwrap();
    bank.update_for_block(
        0,
        None,
        MotionVector { row: 16, col: -8 },
        None,
        CWP_EQUAL,
        0,
        0,
        8,
        8,
        16,
    );
    assert_eq!(
        bank.intrabc_candidates().len(),
        0,
        "ref frame 0 entry lives in ref bank"
    );
    bank.update_for_block(
        find_mv_stack::INTRABC_REF_FRAME,
        None,
        MotionVector { row: 24, col: 32 },
        None,
        CWP_EQUAL,
        0,
        8,
        8,
        8,
        16,
    );
    assert_eq!(bank.intrabc_candidates().len(), 1);

    let grid = NeighbourMvGrid::new_for_tile(0..16, 0..16).unwrap();
    let probe_block = MvBlockContext {
        mi_row: 0,
        mi_col: 0,
        bw4: 8,
        bh4: 8,
        sb_h4: 16,
        ref_frame0: 0,
        ref_frame1: None,
        mi_rows: 16,
        mi_cols: 16,
    };
    let warp_model = [65_536, 1024, -1024, 65_536, 4, -8];
    resolve.warp_param_bank.update(0, warp_model);
    let lookup_ref0 = |resolve: &TileResolveState| {
        find_mv_stack::find_mv_stack(
            &grid,
            &probe_block,
            MotionVector::ZERO,
            resolve.ref_mv_bank.as_ref().map(|bank| (bank, 8)),
            &resolve.warp_param_bank,
            false,
            splot_core::headers::sequence::DrlReorder::Disabled,
            false,
        )
    };
    let expected_ref0_mv = MotionVector { row: 16, col: -8 };
    assert!(
        lookup_ref0(&resolve)
            .candidates()
            .any(|mv| mv == expected_ref0_mv),
        "ref frame 0 entry should be visible in normal lookup before reset"
    );
    assert_eq!(
        resolve.warp_param_bank.find_candidate(
            &grid,
            &probe_block,
            splot_recon::IDENTITY_WARP_PARAMS,
            0,
        ),
        warp_model
    );

    resolve.reset_for_tile(&sequence, &core, 16..32, 0..16, 16);
    assert!(
        !lookup_ref0(&resolve)
            .candidates()
            .any(|mv| mv == expected_ref0_mv),
        "ref frame 0 entry should be cleared after reset"
    );
    assert!(
        resolve
            .ref_mv_bank
            .as_ref()
            .unwrap()
            .intrabc_candidates()
            .is_empty()
    );
    assert_eq!(
        resolve.warp_param_bank.find_candidate(
            &grid,
            &probe_block,
            splot_recon::IDENTITY_WARP_PARAMS,
            0,
        ),
        splot_recon::IDENTITY_WARP_PARAMS
    );

    sequence.inter.as_mut().unwrap().enable_refmvbank = false;
    resolve.reset_for_tile(&sequence, &core, 0..16, 0..16, 16);
    assert!(resolve.ref_mv_bank.is_none());

    sequence.inter.as_mut().unwrap().enable_refmvbank = true;
    resolve.reset_for_tile(&sequence, &core, 0..16, 0..16, 16);
    assert!(
        resolve
            .ref_mv_bank
            .as_ref()
            .unwrap()
            .intrabc_candidates()
            .is_empty()
    );
}
