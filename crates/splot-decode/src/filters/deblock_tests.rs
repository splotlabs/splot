// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::grid::DeblockGridStorage;
use super::*;
use crate::filters::source::DeblockedWindow;
use crate::test_support::{
    copy_rows_to_workspace, frontier_rows, yuv420_workspace, yuv420_workspace_with,
};

fn build_mi_grid(
    blocks: &[DeblockBlock],
    mi_rows: usize,
    mi_cols: usize,
    storage: &mut DeblockGridStorage,
) -> Result<MiGridStorage, DeblockError> {
    let mut grid = MiGridStorage::new(mi_cols, storage);
    grid.reset(mi_rows)?;
    grid.fill((mi_rows, mi_cols), blocks, 0)?;
    Ok(grid)
}

fn overlay_mi_grid(
    blocks: &[DeblockBlock],
    (mi_rows, mi_cols): (usize, usize),
    (sub_x, sub_y): (usize, usize),
    storage: &mut Vec<MiCell>,
) -> Result<MiGridStorage, DeblockError> {
    let mut grid = MiGridStorage::new_chroma(mi_cols, (sub_x, sub_y), storage);
    grid.reset(mi_rows)?;
    grid.fill((mi_rows, mi_cols), blocks, 0)?;
    Ok(grid)
}

/// The cell facts of luma, or with `chroma` of the chroma planes, painted
/// from the records the frame deblock lays out.
fn plane_facts(
    luma: &[DeblockBlock],
    chroma: Option<&[DeblockBlock]>,
    (mi_rows, mi_cols): (usize, usize),
) -> PlaneFacts {
    let mut facts = PlaneFacts::default();
    let extent = (mi_rows, mi_cols);
    match chroma {
        None => {
            facts.reset(extent, PlaneId::Y).unwrap();
            facts.paint_records(luma, extent, (0, 0));
        }
        Some(records) => {
            let cells = (mi_rows.div_ceil(2), mi_cols.div_ceil(2));
            facts.reset(cells, PlaneId::U).unwrap();
            facts.paint_records(records, extent, (1, 1));
        }
    }
    facts
}

pub(super) const fn prediction(r: usize, c: usize, tx: usize) -> DeblockPredictionUnit {
    DeblockPredictionUnit::new(r, c, tx)
}

pub(super) fn with_plane_ctx<T: ReconSample, R>(
    ws: &mut CurrentFrameWorkspace<T>,
    plane: PlaneId,
    f: impl FnOnce(&mut PlaneCtx<'_, '_, T>) -> R,
) -> R {
    let (width, height) = coded_plane_dimensions(ws, plane).unwrap();
    let mut frame = ws.as_frame_mut().unwrap();
    let view = frame.plane_mut(plane).unwrap();
    let stride = view.stride_samples();
    let mut band = PlaneBand::plane(view.samples_mut(), stride, width, height);
    let mut ctx = PlaneCtx::new(&mut band).unwrap();
    f(&mut ctx)
}

pub(super) fn deblock_blocks(mi_rows: usize, mi_cols: usize) -> Vec<DeblockBlock> {
    let mut blocks = Vec::new();
    for r in (0..mi_rows).step_by(8) {
        for c in (0..mi_cols).step_by(8) {
            blocks.push(DeblockBlock {
                r: r as u16,
                c: c as u16,
                prediction: prediction(r, c, 3),
                n4w: 8,
                n4h: 8,
                tx: 3,
                sub_pu_size: None,
                qindex: 100,
                skip: false,
                lossless: false,
            });
        }
    }
    blocks
}

pub(super) const fn filter(apply_deblocking_filter: [bool; 4]) -> DeblockingFilterParams {
    DeblockingFilterParams::new(apply_deblocking_filter, [false; 4], [0; 4])
}

pub(super) fn source_from_workspace<T: ReconSample>(
    workspace: &mut CurrentFrameWorkspace<T>,
) -> FrontierRows<T> {
    let replacement = CurrentFrameWorkspace::<T>::new(workspace.info(), T::default()).unwrap();
    frontier_rows(core::mem::replace(workspace, replacement)).1
}

#[expect(clippy::too_many_arguments)]
fn deblock_through_live_source<T: ReconSample>(
    workspace: &mut CurrentFrameWorkspace<T>,
    blocks: &[DeblockBlock],
    mi_rows: usize,
    mi_cols: usize,
    filter: DeblockingFilterParams,
    tile_info: Option<&TileInfo>,
    disable_loopfilters_across_tiles: bool,
    quant_deltas: DeblockQuantDeltas,
    bit_depth: BitDepth,
) -> Result<(), DeblockError> {
    let Some(mut sections) = FrameDeblock::prepare(
        blocks,
        blocks,
        mi_rows,
        mi_cols,
        filter,
        tile_info,
        disable_loopfilters_across_tiles,
        quant_deltas,
        (1, 1),
        &mut DeblockGridStorage::default(),
    ) else {
        return Ok(());
    };
    let mut source = source_from_workspace(workspace);
    crate::test_support::with_auto_backend!(backend => {
        sections.advance_source(backend, &mut source, mi_rows, bit_depth)
    })?;
    copy_rows_to_workspace(&mut source, workspace);
    Ok(())
}

fn fill_rect(
    ws: &mut CurrentFrameWorkspace<u8>,
    plane: PlaneId,
    x_range: core::ops::Range<usize>,
    y_range: core::ops::Range<usize>,
    sample: u8,
) {
    for y in y_range {
        for x in x_range.clone() {
            ws.set_reconstructed_sample(plane, x, y, sample).unwrap();
        }
    }
}

fn run_deblock(
    ws: &mut CurrentFrameWorkspace<u8>,
    blocks: &[DeblockBlock],
    mi_rows: usize,
    mi_cols: usize,
    apply_deblocking_filter: [bool; 4],
) {
    let mut filter = filter(apply_deblocking_filter);
    filter.allow_df_sub_pu = blocks.iter().any(|block| block.sub_pu_size.is_some());
    deblock_through_live_source(
        ws,
        blocks,
        mi_rows,
        mi_cols,
        filter,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
    )
    .unwrap();
}

#[test]
fn one_row_advance_matches_the_whole_frame_deblock() {
    let mi_rows = 8;
    let mi_cols = 16;
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let make_workspace = || {
        let mut workspace = yuv420_workspace(64, 32, 0);
        fill_rect(&mut workspace, PlaneId::Y, 0..32, 0..32, 100);
        fill_rect(&mut workspace, PlaneId::Y, 32..64, 0..32, 108);
        workspace
    };
    let mut combined = make_workspace();
    let mut staged = make_workspace();
    let params = filter([true; 4]);

    deblock_through_live_source(
        &mut combined,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
    )
    .unwrap();
    let mut plan = FrameDeblock::prepare(
        &blocks,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    let mut staged_source = source_from_workspace(&mut staged);
    crate::test_support::with_auto_backend!(backend => {
        plan.advance_source(backend, &mut staged_source, mi_rows, BitDepth::Eight)
    })
    .unwrap();
    copy_rows_to_workspace(&mut staged_source, &mut staged);

    let combined =
        splot_recon::DecodedFrameHashInput::new(&combined.freeze().unwrap()).compute_hash();
    let staged = splot_recon::DecodedFrameHashInput::new(&staged.freeze().unwrap()).compute_hash();
    assert_eq!(staged, combined);
}

fn patterned_yuv420_workspace(width: usize, height: usize) -> CurrentFrameWorkspace<u8> {
    let mut workspace = yuv420_workspace(width, height, 0);
    fill_pattern(&mut workspace);
    workspace
}

fn patterned_yuv420_workspace_with_visible_height(
    width: usize,
    height: usize,
    visible_height: usize,
) -> CurrentFrameWorkspace<u8> {
    let info = splot_recon::DecodedFrameInfo::new(
        splot_recon::OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Yuv420,
        splot_recon::PlaneSize::new(width, height).unwrap(),
        splot_recon::PlaneRect::new(0, 0, width, visible_height).unwrap(),
    )
    .unwrap();
    let mut workspace = CurrentFrameWorkspace::new(info, 0).unwrap();
    fill_pattern(&mut workspace);
    workspace
}

fn fill_pattern(workspace: &mut CurrentFrameWorkspace<u8>) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let (plane_width, plane_height) = coded_plane_dimensions(workspace, plane).unwrap();
        let shift = usize::from(plane != PlaneId::Y);
        for y in 0..plane_height {
            for x in 0..plane_width {
                let band = ((x / (32 >> shift)) + (y / (32 >> shift))) & 1;
                workspace
                    .set_reconstructed_sample(plane, x, y, 100 + 8 * band as u8)
                    .unwrap();
            }
        }
    }
}

fn assert_workspace_samples_eq(
    actual: &CurrentFrameWorkspace<u8>,
    expected: &CurrentFrameWorkspace<u8>,
) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        assert_eq!(
            actual.plane(plane).unwrap().samples(),
            expected.plane(plane).unwrap().samples(),
            "{plane:?} samples differ"
        );
    }
}

fn two_by_two_tile_info() -> TileInfo {
    use splot_core::bitio::BitReader;
    use splot_core::headers::frame::{CoreSeqTileView, FrameSize, parse_tile_info};
    use splot_core::headers::sequence::{LevelIdx, SuperblockSize, Tier};
    use splot_core::span::ByteOffset;
    use splot_core::tile::TileParams;

    let view = CoreSeqTileView {
        seq_tile_info_present_flag: true,
        allow_tile_info_change: false,
        seq_tile_params: Some(TileParams {
            tile_cols: 2,
            tile_rows: 2,
            tile_cols_log2: 1,
            tile_rows_log2: 1,
            sb_cols: 2,
            sb_rows: 2,
            uniform_spacing: true,
            covers_cols: true,
            covers_rows: true,
        }),
        seq_sb_col_starts: std::sync::Arc::from(Vec::new()),
        seq_sb_row_starts: std::sync::Arc::from(Vec::new()),
        seq_sb_size: SuperblockSize::Block64x64,
        use_256x256_superblock: false,
        use_128x128_superblock: false,
        enable_avg_cdf: true,
        avg_cdf_type: 1,
        seq_tier: Tier::Main,
        seq_level_idx: LevelIdx::from_bits(0),
    };
    let data = [0_u8];
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    parse_tile_info(
        &mut reader,
        &view,
        FrameSize::new(128, 128),
        true,
        false,
        false,
    )
    .unwrap()
}

#[test]
fn incremental_deblock_matches_whole_frame_across_superblock_rows_and_chroma() {
    let mi_rows = 32;
    let mi_cols = 32;
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let params = filter([true; 4]);
    let mut expected = patterned_yuv420_workspace(128, 128);
    let mut actual = patterned_yuv420_workspace(128, 128);

    deblock_through_live_source(
        &mut expected,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
    )
    .unwrap();
    let mut plan = FrameDeblock::prepare(
        &blocks,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    let mut source = source_from_workspace(&mut actual);
    for mi_row_end in [16, 32] {
        crate::test_support::with_auto_backend!(backend => {
            plan.advance_source(backend, &mut source, mi_row_end, BitDepth::Eight)
        })
        .unwrap();
    }

    assert_eq!(plan.final_luma_rows(1), 128);
    copy_rows_to_workspace(&mut source, &mut actual);
    assert_workspace_samples_eq(&actual, &expected);
}

#[test]
fn records_appended_per_superblock_row_deblock_like_the_whole_frame() {
    let (mi_rows, mi_cols) = (32, 32);
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let mut chroma = ChromaDeblockRecords::default();
    let mut parts = [
        ChromaDeblockRecords::default(),
        ChromaDeblockRecords::default(),
    ];
    for (index, block) in blocks.iter().enumerate() {
        let block = DeblockBlock {
            qindex: 60 + 20 * (index % 4) as u16,
            ..*block
        };
        let part = &mut parts[usize::from(block.r >= 16)];
        chroma.push(block);
        part.push(block);
    }
    let params = filter([true; 4]);
    let prepare = |blocks: &[DeblockBlock], chroma: &[DeblockBlock]| {
        FrameDeblock::prepare(
            blocks,
            chroma,
            mi_rows,
            mi_cols,
            params,
            None,
            false,
            DeblockQuantDeltas::ZERO,
            (1, 1),
            &mut DeblockGridStorage::default(),
        )
        .unwrap()
    };
    let mut expected = patterned_yuv420_workspace(128, 128);
    let mut source = source_from_workspace(&mut expected);
    crate::test_support::with_auto_backend!(backend => {
        prepare(&blocks, &chroma).advance_source(backend, &mut source, mi_rows, BitDepth::Eight)
    })
    .unwrap();
    copy_rows_to_workspace(&mut source, &mut expected);

    let mut actual = patterned_yuv420_workspace(128, 128);
    let mut source = source_from_workspace(&mut actual);
    let mut plan = prepare(&[], &[]);
    let split = blocks.iter().position(|block| block.r >= 16).unwrap();
    let luma = [blocks[..split].to_vec(), blocks[split..].to_vec()];
    for ((mut luma, mut part), advance) in luma.into_iter().zip(parts).zip([10, 32]) {
        plan.append_records(&mut luma, &mut part);
        crate::test_support::with_auto_backend!(backend => {
            plan.advance_source(backend, &mut source, advance, BitDepth::Eight)
        })
        .unwrap();
    }
    copy_rows_to_workspace(&mut source, &mut actual);
    assert_workspace_samples_eq(&actual, &expected);
}

#[test]
fn in_place_deblock_matches_workspace_across_stripe_windows() {
    let mi_rows = 32;
    let mi_cols = 32;
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let params = filter([true; 4]);
    let mut expected = patterned_yuv420_workspace(128, 128);
    let mut source = source_from_workspace(&mut patterned_yuv420_workspace(128, 128));

    deblock_through_live_source(
        &mut expected,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
    )
    .unwrap();
    let mut plan = FrameDeblock::prepare(
        &blocks,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        plan.advance_source(backend, &mut source, 16, BitDepth::Eight)
    })
    .unwrap();
    let (mut earlier, mut carry) = (DeblockedWindow::default(), DeblockedWindow::default());
    earlier.fill(&mut source, &mut carry, (0, 32), 8).unwrap();
    crate::test_support::with_auto_backend!(backend => {
        plan.advance_source(backend, &mut source, 32, BitDepth::Eight)
    })
    .unwrap();
    let mut later = DeblockedWindow::default();
    later.fill(&mut source, &mut carry, (32, 128), 0).unwrap();

    for (window, end) in [(&earlier, 16), (&later, 64)] {
        let actual = window.planes().unwrap();
        for (plane, actual) in [
            (PlaneId::Y, Some(actual.y)),
            (PlaneId::U, actual.u),
            (PlaneId::V, actual.v),
        ] {
            let actual = actual.unwrap();
            let expected = expected.plane(plane).unwrap();
            let width = expected.storage_size().width();
            let stride = expected.stride_samples();
            let end = end << usize::from(plane == PlaneId::Y);
            for y in actual.origin_y()..actual.end_y().min(end) {
                assert_eq!(
                    actual.row(y).unwrap(),
                    &expected.samples()[y * stride..y * stride + width],
                    "{plane:?} row {y} differs"
                );
            }
        }
    }
}

#[test]
fn owned_deblock_records_return_on_finish_and_keep_their_storage() {
    let mi_rows = 32;
    let mi_cols = 32;
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let params = filter([true; 4]);
    let mut borrowed = patterned_yuv420_workspace(128, 128);
    let mut owned = patterned_yuv420_workspace(128, 128);
    let mut borrowed_plan = FrameDeblock::prepare(
        &blocks,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    let owned_blocks = blocks.clone();
    let owned_pointer = owned_blocks.as_ptr();
    let owned_capacity = owned_blocks.capacity();
    let fixture = include_bytes!(
        "../../../../tests/conformance/vectors/valid/\
         syn-2frame-multirow-inter-64x256-10bit-q100.ivf"
    );
    let (_, core) = crate::prediction::inter::test_support::fixture_sequence_and_key_core(fixture);
    let mut owned_plan = FrameDeblock::prepare_owned(
        OwnedDeblockRecords {
            grids: crate::filters::deblock::DeblockGridStorage::default(),
            blocks: owned_blocks,
            chroma: blocks.clone(),
            has_sub_pu: [false; 2],
            bru_modes: None,
            buffers: None,
        },
        mi_rows,
        mi_cols,
        params,
        core.tile_info.clone(),
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
    )
    .unwrap();

    let mut borrowed_source = source_from_workspace(&mut borrowed);
    let mut owned_source = source_from_workspace(&mut owned);
    for mi_row_end in [16, 32] {
        crate::test_support::with_auto_backend!(backend => {
            borrowed_plan.advance_source(backend, &mut borrowed_source, mi_row_end, BitDepth::Eight)
        })
        .unwrap();
        crate::test_support::with_auto_backend!(backend => {
            owned_plan.advance_source(backend, &mut owned_source, mi_row_end, BitDepth::Eight)
        })
        .unwrap();
    }

    copy_rows_to_workspace(&mut borrowed_source, &mut borrowed);
    copy_rows_to_workspace(&mut owned_source, &mut owned);
    assert_workspace_samples_eq(&owned, &borrowed);
    let mut records = owned_plan.finish();
    assert_eq!(records.blocks.len(), blocks.len());
    assert_eq!(records.blocks.as_ptr(), owned_pointer);
    assert_eq!(records.blocks.capacity(), owned_capacity);
    assert_eq!(records.chroma.len(), blocks.len());
    let addresses = |storage: &DeblockGridStorage| {
        (
            storage.cells.as_ptr(),
            storage.chroma.as_ptr(),
            storage.facts.each_ref().map(|facts| {
                (
                    facts.keys.as_ptr(),
                    facts.info.as_ptr(),
                    facts.qindex.as_ptr(),
                )
            }),
        )
    };
    let original = addresses(&records.grids);
    for iteration in 0..1200 {
        let active = if iteration % 2 == 0 {
            [true, true, false, false]
        } else {
            [true; 4]
        };
        let plan = FrameDeblock::prepare_owned(
            records,
            mi_rows,
            mi_cols,
            filter(active),
            core.tile_info.clone(),
            false,
            DeblockQuantDeltas::ZERO,
            (1, 1),
        )
        .unwrap();
        records = plan.finish();
        assert_eq!(addresses(&records.grids), original);
    }
}

#[test]
fn incremental_deblock_enforces_frontiers_and_leases_exact_window() {
    let mi_rows = 32;
    let mi_cols = 32;
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let params = filter([true; 4]);
    let mut workspace = patterned_yuv420_workspace(128, 128);
    let mut plan = FrameDeblock::prepare(
        &blocks,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();

    assert_eq!(plan.final_luma_rows(1), 0);
    let mut source = source_from_workspace(&mut workspace);
    crate::test_support::with_auto_backend!(backend => {
        plan.advance_source(backend, &mut source, 16, BitDepth::Eight)
    })
    .unwrap();
    assert_eq!(plan.final_luma_rows(0), 56);
    assert_eq!(plan.final_luma_rows(1), 48);

    let mut window = DeblockedWindow::default();
    assert!(
        window
            .fill(&mut source, &mut DeblockedWindow::default(), (0, 33), 8)
            .is_err()
    );
    window
        .fill(&mut source, &mut DeblockedWindow::default(), (0, 32), 8)
        .unwrap();
    let planes = window.planes().unwrap();
    assert_eq!((planes.y.origin_y(), planes.y.end_y()), (0, 40));
    assert_eq!(
        (planes.u.unwrap().origin_y(), planes.u.unwrap().end_y()),
        (0, 24)
    );
}

#[test]
fn incremental_deblock_clamps_completed_window_to_clipped_frame_height() {
    let mi_rows = 18;
    let mi_cols = 16;
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let params = filter([true; 4]);
    let mut expected = patterned_yuv420_workspace_with_visible_height(64, 72, 70);
    let mut actual = patterned_yuv420_workspace_with_visible_height(64, 72, 70);

    deblock_through_live_source(
        &mut expected,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
    )
    .unwrap();
    let mut plan = FrameDeblock::prepare(
        &blocks,
        &blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    let mut source = source_from_workspace(&mut actual);
    crate::test_support::with_auto_backend!(backend => {
        plan.advance_source(backend, &mut source, mi_rows, BitDepth::Eight)
    })
    .unwrap();
    assert_eq!(plan.final_luma_rows(1), 72);
    copy_rows_to_workspace(&mut source, &mut actual);
    assert_workspace_samples_eq(&actual, &expected);
    let mut window = DeblockedWindow::default();
    window
        .fill(&mut source, &mut DeblockedWindow::default(), (0, 70), 16)
        .unwrap();
    assert_eq!(window.planes().unwrap().y.end_y(), 72);
}

#[test]
fn incremental_deblock_matches_tile_boundary_rules() {
    let mi_rows = 32;
    let mi_cols = 32;
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let params = filter([true; 4]);
    let tile_info = two_by_two_tile_info();
    assert_eq!(tile_info.mi_col_starts.as_ref(), [0, 16, 32].as_slice());
    assert_eq!(tile_info.mi_row_starts.as_ref(), [0, 16, 32].as_slice());

    for disable_loopfilters_across_tiles in [false, true] {
        let make_workspace = || {
            let mut workspace = yuv420_workspace(128, 128, 100);
            fill_rect(&mut workspace, PlaneId::Y, 64..128, 0..128, 108);
            workspace
        };
        let mut expected = make_workspace();
        let mut actual = make_workspace();
        deblock_through_live_source(
            &mut expected,
            &blocks,
            mi_rows,
            mi_cols,
            params,
            Some(&tile_info),
            disable_loopfilters_across_tiles,
            DeblockQuantDeltas::ZERO,
            BitDepth::Eight,
        )
        .unwrap();
        let mut plan = FrameDeblock::prepare(
            &blocks,
            &blocks,
            mi_rows,
            mi_cols,
            params,
            Some(&tile_info),
            disable_loopfilters_across_tiles,
            DeblockQuantDeltas::ZERO,
            (1, 1),
            &mut DeblockGridStorage::default(),
        )
        .unwrap();
        let mut source = source_from_workspace(&mut actual);
        crate::test_support::with_auto_backend!(backend => {
            plan.advance_source(backend, &mut source, mi_rows, BitDepth::Eight)
        })
        .unwrap();
        copy_rows_to_workspace(&mut source, &mut actual);
        assert_workspace_samples_eq(&actual, &expected);

        let p0 = actual.reconstructed_sample(PlaneId::Y, 63, 16).unwrap();
        let q0 = actual.reconstructed_sample(PlaneId::Y, 64, 16).unwrap();
        if disable_loopfilters_across_tiles {
            assert_eq!((p0, q0), (100, 108));
        } else {
            assert_smoothed_step(p0, q0, "cross-tile edge must filter");
        }
    }
}

#[test]
fn tip_filter_widths_follow_unit_and_chroma_superblock_edges() {
    assert_eq!(deblock_filter_max_width(8, false, false), (3, 3));
    assert_eq!(deblock_filter_max_width(16, false, true), (6, 6));
    assert_eq!(deblock_filter_max_width(4, true, true), (1, 1));
    assert_eq!(deblock_filter_max_width(8, true, true), (2, 3));
    assert_eq!(deblock_filter_max_width(8, true, false), (3, 3));
    assert_eq!(deblock_filter_max_width(32, false, false), (8, 8));
    assert_eq!(deblock_filter_max_width(32, true, true), (2, 4));
}

#[test]
fn sub_pu_filter_dimensions_follow_filt_max_size() {
    assert_eq!(sub_pu_filter_dimension(64, 8, true), (8, true));
    assert_eq!(sub_pu_filter_dimension(8, 8, false), (4, true));
    assert_eq!(sub_pu_filter_dimension(16, 16, false), (8, true));
    assert_eq!(sub_pu_filter_dimension(4, 8, false), (4, false));
}

#[test]
fn explicit_sub_pu_dimensions_follow_pass_and_chroma_subsampling() {
    let mut blocks = deblock_blocks(1, 1);
    blocks[0].sub_pu_size = Some(DeblockSubPuSize::square(8));
    assert_eq!(sub_pu_dimension(&blocks[0], 0, 1, 1), 4);
    assert_eq!(sub_pu_dimension(&blocks[0], 1, 1, 1), 4);

    blocks[0].sub_pu_size = Some(DeblockSubPuSize::new(16, 8));
    assert_eq!(sub_pu_dimension(&blocks[0], 0, 1, 1), 8);
    assert_eq!(sub_pu_dimension(&blocks[0], 1, 1, 1), 4);
}

#[test]
fn tip_deblocking_smooths_prediction_unit_boundaries() {
    let mut ws = yuv420_workspace(32, 32, 0);
    fill_rect(&mut ws, PlaneId::Y, 0..16, 0..32, 100);
    fill_rect(&mut ws, PlaneId::Y, 16..32, 0..32, 108);

    crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
        backend,
        &mut ws,
        16,
        QuantizationParams::inferred_tip(100, 0, 0),
        0,
        None,
        false,
        BitDepth::Eight,
    ))
    .unwrap();

    assert_smoothed_step(
        ws.reconstructed_sample(PlaneId::Y, 15, 8).unwrap(),
        ws.reconstructed_sample(PlaneId::Y, 16, 8).unwrap(),
        "TIP prediction-unit boundary must be filtered",
    );
}

#[test]
fn tip_tile_edges_map_subsampled_plane_coordinates_to_luma_mi() {
    let col_starts = [0, 16, 32];
    let row_starts = [0, 8, 16];
    assert!(tip_tile_edge(Some(&col_starts), 64, 0));
    assert!(tip_tile_edge(Some(&col_starts), 32, 1));
    assert!(tip_tile_edge(Some(&row_starts), 32, 0));
    assert!(tip_tile_edge(Some(&row_starts), 16, 1));
    assert!(!tip_tile_edge(Some(&col_starts), 16, 0));
    assert!(!tip_tile_edge(None, 64, 0));
}

#[test]
fn tip_deblocking_obeys_cross_tile_filtering_flag() {
    let col_starts = [0, 16, 32];
    let row_starts = [0, 8, 16];
    let run = |disable_loopfilters_across_tiles| {
        let mut workspace = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
            128,
            64,
            BitDepth::Eight,
            PixelFormat::Yuv420,
        )
        .unwrap();
        fill_rect(&mut workspace, PlaneId::Y, 0..64, 0..64, 100);
        fill_rect(&mut workspace, PlaneId::Y, 64..128, 0..64, 108);
        crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
            backend,
            &mut workspace,
            16,
            QuantizationParams::inferred_tip(100, 0, 0),
            0,
            Some((&col_starts, &row_starts)),
            disable_loopfilters_across_tiles,
            BitDepth::Eight,
        ))
        .unwrap();
        workspace
    };

    let disabled = run(true);
    assert_eq!(disabled.reconstructed_sample(PlaneId::Y, 63, 8), Ok(100));
    assert_eq!(disabled.reconstructed_sample(PlaneId::Y, 64, 8), Ok(108));

    let enabled = run(false);
    assert_smoothed_step(
        enabled.reconstructed_sample(PlaneId::Y, 63, 8).unwrap(),
        enabled.reconstructed_sample(PlaneId::Y, 64, 8).unwrap(),
        "TIP tile edge filters when cross-tile loop filtering is enabled",
    );
}

#[test]
fn tip_deblocking_handles_yuv422_and_yuv444_chroma_geometry() {
    for (pixel_format, chroma_width, boundary) in
        [(PixelFormat::Yuv422, 16, 8), (PixelFormat::Yuv444, 32, 16)]
    {
        let mut workspace = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
            32,
            32,
            BitDepth::Eight,
            pixel_format,
        )
        .unwrap();
        fill_rect(&mut workspace, PlaneId::U, 0..boundary, 0..32, 100);
        fill_rect(
            &mut workspace,
            PlaneId::U,
            boundary..chroma_width,
            0..32,
            108,
        );
        crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
            backend,
            &mut workspace,
            16,
            QuantizationParams::inferred_tip(100, 0, 0),
            0,
            None,
            false,
            BitDepth::Eight,
        ))
        .unwrap();
        assert_smoothed_step(
            workspace
                .reconstructed_sample(PlaneId::U, boundary - 1, 8)
                .unwrap(),
            workspace
                .reconstructed_sample(PlaneId::U, boundary, 8)
                .unwrap(),
            "TIP deblocking must use the coded chroma plane geometry",
        );
    }
}

fn edge_test_grid(curr_skip: bool) -> MiGrid<'static> {
    edge_test_grid_with_metadata(curr_skip, false)
}

fn edge_test_grid_with_metadata(curr_skip: bool, prediction_boundary: bool) -> MiGrid<'static> {
    let qindex = if prediction_boundary { 215 } else { 100 };
    let blocks = Box::leak(Box::new([
        DeblockBlock {
            r: 0,
            c: (if prediction_boundary { 0 } else { 2 }) as u16,
            prediction: prediction(0, 2, 3),
            n4w: 1,
            n4h: 1,
            tx: 3,
            sub_pu_size: None,
            qindex,
            skip: false,
            lossless: false,
        },
        DeblockBlock {
            r: 0,
            c: 0,
            prediction: prediction(0, 0, 3),
            n4w: 1,
            n4h: 1,
            tx: 3,
            sub_pu_size: None,
            qindex,
            skip: curr_skip,
            lossless: false,
        },
    ]));
    let mut cells = vec![MiCell::default(); 4 * 16];
    cells[4].base = 1;
    cells[5].base = 2;
    let storage = Box::leak(Box::new(MiGridStorage::from_cells(16, cells)));
    MiGrid::new(storage, None, blocks, &[])
}

#[test]
fn batched_passes_match_every_edge_alone_in_spec_order() {
    let block = |r: usize, c: usize, n4w, n4h, tx: u8, pu: (usize, usize), sub_pu, skip, qindex| {
        DeblockBlock {
            r: r as u16,
            c: c as u16,
            prediction: prediction(pu.0, pu.1, 1),
            n4w,
            n4h,
            tx,
            sub_pu_size: sub_pu,
            qindex,
            skip,
            lossless: false,
        }
    };
    let square = Some(DeblockSubPuSize::square(8));
    let wide = Some(DeblockSubPuSize::new(16, 8));
    let blocks = [
        block(0, 0, 4, 8, 9, (0, 0), None, false, 100),
        block(0, 4, 4, 4, 2, (0, 4), square, false, 180),
        block(4, 4, 4, 4, 2, (0, 4), square, false, 180),
        block(0, 8, 8, 4, 10, (0, 8), None, false, 160),
        block(4, 8, 4, 4, 2, (4, 8), None, true, 140),
        block(4, 12, 4, 4, 2, (4, 8), None, true, 140),
        block(8, 0, 8, 8, 3, (8, 0), wide, false, 90),
        block(8, 8, 8, 8, 3, (8, 0), wide, false, 90),
    ];
    let (mi_rows, mi_cols) = (16, 16);
    let storage = build_mi_grid(
        &blocks,
        mi_rows,
        mi_cols,
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    let facts = plane_facts(&blocks, None, (mi_rows, mi_cols));
    let grid = MiGrid {
        facts: Some(&facts),
        ..MiGrid::new(&storage, None, &blocks, &[])
    };
    assert_walk_matches_every_edge(&grid, 0, (64, 64), (mi_rows, mi_cols));
}

#[test]
fn batched_passes_match_every_edge_alone_across_frame_edges_and_chroma() {
    let block = |r: usize, c: usize, n4w, n4h, tx: u8, pu: (usize, usize), sub_pu, skip, qindex| {
        DeblockBlock {
            r: r as u16,
            c: c as u16,
            prediction: prediction(pu.0, pu.1, 1),
            n4w,
            n4h,
            tx,
            sub_pu_size: sub_pu,
            qindex,
            skip,
            lossless: false,
        }
    };
    let tall = Some(DeblockSubPuSize::new(64, 8));
    let blocks = [
        block(0, 0, 24, 8, 2, (0, 0), None, false, 100),
        block(0, 24, 8, 4, 1, (0, 24), None, true, 160),
        DeblockBlock {
            lossless: true,
            ..block(4, 24, 8, 4, 1, (4, 24), None, false, 70)
        },
        block(
            0,
            32,
            8,
            8,
            2,
            (0, 32),
            Some(DeblockSubPuSize::square(4)),
            false,
            150,
        ),
        block(0, 40, 1, 8, 0, (0, 40), None, false, 120),
        block(0, 41, 3, 8, 0, (0, 41), None, false, 200),
        block(8, 0, 8, 12, 1, (8, 0), tall, false, 90),
        block(8, 8, 8, 12, 1, (8, 0), None, true, 90),
        block(8, 16, 12, 4, 2, (8, 16), None, false, 140),
        block(12, 16, 12, 6, 1, (12, 16), None, false, 60),
        block(18, 16, 3, 1, 1, (18, 16), None, false, 60),
        DeblockBlock {
            lossless: true,
            ..block(18, 19, 9, 1, 1, (18, 19), None, false, 60)
        },
        block(19, 16, 12, 1, 1, (19, 16), None, false, 60),
        block(8, 28, 16, 12, 3, (8, 28), None, true, 180),
        block(20, 0, 15, 1, 3, (20, 0), None, false, 220),
        DeblockBlock {
            lossless: true,
            ..block(21, 0, 15, 7, 2, (21, 0), None, false, 40)
        },
        block(20, 15, 8, 8, 3, (20, 15), None, false, 220),
        DeblockBlock {
            lossless: true,
            ..block(20, 23, 21, 8, 3, (20, 23), None, false, 150)
        },
    ];
    let (mi_rows, mi_cols) = (28, 44);
    let storage = build_mi_grid(
        &blocks,
        mi_rows,
        mi_cols,
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    let frame = (4 * mi_cols - 2, 4 * mi_rows - 2);
    let facts = plane_facts(&blocks, None, (mi_rows, mi_cols));
    let grid = MiGrid {
        facts: Some(&facts),
        ..MiGrid::new(&storage, None, &blocks, &[])
    };
    assert_walk_matches_every_edge(&grid, 0, frame, (mi_rows, mi_cols));

    let mut chroma = blocks.to_vec();
    chroma.push(block(0, 40, 4, 8, 1, (0, 40), None, false, 60));
    chroma.push(block(8, 16, 12, 12, 2, (8, 16), None, false, 60));
    let overlay = overlay_mi_grid(
        &chroma,
        (mi_rows, mi_cols),
        (1, 1),
        &mut DeblockGridStorage::default().chroma,
    )
    .unwrap();
    let facts = plane_facts(&blocks, Some(&chroma), (mi_rows, mi_cols));
    let grid = MiGrid {
        facts: Some(&facts),
        ..MiGrid::new(&storage, Some(&overlay), &blocks, &chroma)
    };
    assert_walk_matches_every_edge(&grid, 1, frame, (mi_rows, mi_cols));
}

/// A step-and-gradient pattern with a noisy quadrant, so that some edges
/// filter wide, some narrow and some not at all.
fn walk_test_workspace(width: usize, height: usize) -> CurrentFrameWorkspace<u8> {
    let mut workspace = yuv420_workspace(width, height, 0);
    for plane in [PlaneId::Y, PlaneId::U] {
        let (plane_width, plane_height) = coded_plane_dimensions(&workspace, plane).unwrap();
        for y in 0..plane_height {
            for x in 0..plane_width {
                let step = 10 * (((x >> 4) ^ (y >> 3)) & 1);
                let noisy = x < plane_width / 2 && y >= plane_height / 2;
                let noise = if noisy { (x * 7 + y * 5) % 5 } else { 0 };
                let value = 80 + ((x + 2 * y) >> 2) % 64 + step + noise;
                workspace
                    .set_reconstructed_sample(plane, x, y, value as u8)
                    .unwrap();
            }
        }
    }
    workspace
}

/// Filters one edge on its own, as the § 7.17 pass loops visit it, through
/// the per-line spec primitives.
fn filter_edge_alone<const PLANE: usize, const PASS: usize>(
    ctx: &mut PlaneCtx<'_, '_, u8>,
    grid: &MiGrid<'_>,
    plane_pass: PlanePass,
    row: usize,
    col: usize,
) {
    if PASS == 0 && col == 0 || PASS == 1 && row == 0 {
        return;
    }
    let geometry = PassGeometry {
        mi_rows: usize::MAX,
        mi_cols: usize::MAX,
        tile_starts: None,
        disable_loopfilters_across_tiles: false,
        width: ctx.width,
        height: ctx.height,
    };
    let strengths = StrengthCache::new(0, 0, BitDepth::Eight);
    let context = plane_pass.edge_context(row, col, false);
    let edge = edges::edge_at::<PLANE, PASS>(grid, context, &geometry, &strengths).unwrap();
    if !edge.is_none() {
        let (x_p, y_p) = (
            (col * MI_SIZE) >> plane_pass.plane_sub_x,
            (row * MI_SIZE) >> plane_pass.plane_sub_y,
        );
        filter_edge_lines::<u8, PASS>((x_p, y_p, edge), ctx, BitDepth::Eight).unwrap();
    }
}

/// Asserts that both batched passes over `plane` filter exactly what
/// visiting every on-screen edge alone in pass order does, with and without
/// sub-PU edges, and that this filters a meaningful share of the plane.
fn assert_walk_matches_every_edge(
    grid: &MiGrid<'_>,
    plane: usize,
    frame: (usize, usize),
    mi: (usize, usize),
) {
    for allow_df_sub_pu in [false, true] {
        assert_passes_match_every_edge(grid, plane, frame, mi, allow_df_sub_pu);
    }
}

fn assert_passes_match_every_edge(
    grid: &MiGrid<'_>,
    plane: usize,
    (width, height): (usize, usize),
    (mi_rows, mi_cols): (usize, usize),
    allow_df_sub_pu: bool,
) {
    let plane_id = plane_index_to_id(plane);
    let mut filter = filter([true, true, true, true]);
    filter.allow_df_sub_pu = allow_df_sub_pu;
    let pass = |pass| {
        PlanePass::active(
            plane,
            pass,
            filter,
            DeblockQuantDeltas::ZERO,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            &(0..mi_rows),
        )
        .unwrap()
    };
    let mut walked = walk_test_workspace(width, height);
    with_plane_band(&mut walked, plane_id, |band| {
        let mut edges = PassEdges::default();
        for plane_pass in [pass(0), pass(1)] {
            let geometry = PassGeometry {
                mi_rows,
                mi_cols,
                tile_starts: None,
                disable_loopfilters_across_tiles: false,
                width: band.width,
                height: band.height,
            };
            crate::test_support::with_auto_backend!(backend => {
                edges.build(backend, grid, &plane_pass, &geometry)
            })
            .unwrap();
            let mut ctx = PlaneCtx::new(band).unwrap();
            crate::test_support::with_auto_backend!(backend => {
                if plane_pass.pass == 0 {
                    edges.apply::<u8, 0>(backend, &mut ctx, BitDepth::Eight)
                } else {
                    edges.apply::<u8, 1>(backend, &mut ctx, BitDepth::Eight)
                }
            })
            .unwrap();
        }
    });
    let mut reference = walk_test_workspace(width, height);
    with_plane_ctx(&mut reference, plane_id, |ctx| {
        for plane_pass in [pass(0), pass(1)] {
            let edge = match (plane, plane_pass.pass) {
                (0, 0) => filter_edge_alone::<0, 0>,
                (0, _) => filter_edge_alone::<0, 1>,
                (_, 0) => filter_edge_alone::<1, 0>,
                _ => filter_edge_alone::<1, 1>,
            };
            for row in (0..mi_rows).step_by(1 << plane_pass.plane_sub_y) {
                for col in (0..mi_cols).step_by(1 << plane_pass.plane_sub_x) {
                    edge(ctx, grid, plane_pass, row, col);
                }
            }
        }
    });
    let original = walk_test_workspace(width, height);
    let samples = |workspace: &CurrentFrameWorkspace<u8>| {
        workspace.plane(plane_id).unwrap().samples().to_vec()
    };
    assert_eq!(
        samples(&walked),
        samples(&reference),
        "plane {plane} sub-PU {allow_df_sub_pu}"
    );
    let changed = samples(&reference)
        .iter()
        .zip(samples(&original))
        .filter(|(filtered, original)| **filtered != *original)
        .count();
    assert!(
        changed > 64,
        "the reference filters a meaningful share: {changed}"
    );
}

fn with_plane_band<R>(
    ws: &mut CurrentFrameWorkspace<u8>,
    plane: PlaneId,
    f: impl FnOnce(&mut PlaneBand<'_, u8>) -> R,
) -> R {
    let (width, height) = coded_plane_dimensions(ws, plane).unwrap();
    let mut frame = ws.as_frame_mut().unwrap();
    let view = frame.plane_mut(plane).unwrap();
    let stride = view.stride_samples();
    f(&mut PlaneBand::plane(
        view.samples_mut(),
        stride,
        width,
        height,
    ))
}

fn assert_smoothed_step(p0: u8, q0: u8, reason: &str) {
    assert!(
        (100..=108).contains(&p0) && (100..=108).contains(&q0),
        "smoothing stays within the step band: p0={p0} q0={q0}"
    );
    assert!(p0 > 100 || q0 < 108, "{reason}: p0={p0} q0={q0}");
}

#[test]
fn skipped_block_filters_internal_prediction_unit_edges() {
    let mut ws = yuv420_workspace(32, 8, 100);
    fill_rect(&mut ws, PlaneId::Y, 8..32, 0..8, 108);
    let block = DeblockBlock {
        r: 0,
        c: 0,
        prediction: prediction(0, 0, 3),
        n4w: 8,
        n4h: 2,
        tx: 3,
        sub_pu_size: Some(DeblockSubPuSize::square(8)),
        qindex: 215,
        skip: true,
        lossless: false,
    };

    run_deblock(&mut ws, &[block], 2, 8, [true, false, false, false]);

    assert_smoothed_step(
        ws.reconstructed_sample(PlaneId::Y, 7, 0).unwrap(),
        ws.reconstructed_sample(PlaneId::Y, 8, 0).unwrap(),
        "internal prediction-unit boundary must be filtered",
    );
}

#[test]
fn prediction_unit_geometry_caps_filter_width_at_block_edges() {
    let mut ws = yuv420_workspace(128, 8, 100);
    fill_rect(&mut ws, PlaneId::Y, 64..128, 0..8, 108);
    let block = |c| DeblockBlock {
        r: 0,
        c: c as u16,
        prediction: prediction(0, c, 4),
        n4w: 16,
        n4h: 2,
        tx: 4,
        sub_pu_size: Some(DeblockSubPuSize::square(8)),
        qindex: 215,
        skip: true,
        lossless: false,
    };

    run_deblock(
        &mut ws,
        &[block(0), block(16)],
        2,
        32,
        [true, false, false, false],
    );

    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 60, 0), Ok(100));
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 67, 0), Ok(108));
    assert_smoothed_step(
        ws.reconstructed_sample(PlaneId::Y, 63, 0).unwrap(),
        ws.reconstructed_sample(PlaneId::Y, 64, 0).unwrap(),
        "prediction-unit geometry must cap block-edge filtering",
    );
}

fn yuv420_workspace_10bit(width: usize, height: usize, fill: u16) -> CurrentFrameWorkspace<u16> {
    yuv420_workspace_with(BitDepth::Ten, width, height, fill)
}

fn splat_asymmetric<T: ReconSample>(
    ws: &mut CurrentFrameWorkspace<T>,
    plane: PlaneId,
    max_sample: u16,
) {
    let (width, height) = coded_plane_dimensions(ws, plane).unwrap();
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let coords = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
    for (x, y) in coords {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let value = ((state >> 33) as u16) % (max_sample + 1);
        ws.set_reconstructed_sample(plane, x, y, T::try_from_u16(value).unwrap())
            .unwrap();
    }
}

fn reference_gather<T: ReconSample>(
    ws: &CurrentFrameWorkspace<T>,
    plane: PlaneId,
    perp: PerpLine,
) -> Vec<T> {
    let (width, height) = coded_plane_dimensions(ws, plane).unwrap();
    let max_x = width.saturating_sub(1) as isize;
    let max_y = height.saturating_sub(1) as isize;
    (0..2 * GATHER_HALF)
        .map(|idx| {
            let offset = idx as isize - GATHER_HALF as isize;
            let sx = (perp.x as isize + offset * perp.dx as isize).clamp(0, max_x) as usize;
            let sy = (perp.y as isize + offset * perp.dy as isize).clamp(0, max_y) as usize;
            ws.reconstructed_sample(plane, sx, sy).unwrap()
        })
        .collect()
}

fn reference_apply<T: ReconSample>(
    ws: &mut CurrentFrameWorkspace<T>,
    plane: PlaneId,
    perp: PerpLine,
    params: DeblockSampleFilter,
) {
    let before = reference_gather(ws, plane, perp);
    let mut line = before.clone();
    deblock_sample_filter(&mut line, &params).unwrap();
    let changed: Vec<(usize, T)> = line
        .iter()
        .zip(before.iter())
        .enumerate()
        .filter(|(_, (new, old))| new.to_u16() != old.to_u16())
        .map(|(idx, (&new, _))| (idx, new))
        .collect();
    for (idx, new) in changed {
        let (fx, fy) = perp
            .offset(idx as isize - params.boundary as isize)
            .unwrap();
        ws.set_reconstructed_sample(plane, fx, fy, new).unwrap();
    }
}

fn edge_and_corner_perps(width: usize, height: usize) -> Vec<PerpLine> {
    let mut perps = Vec::new();
    for &(x, y) in &[
        (GATHER_HALF, GATHER_HALF),
        (4, 0),
        (width - 4, height - 1),
        (width / 2, height / 2),
        (0, height - 4),
        (width - 1, 4),
    ] {
        perps.push(PerpLine::new(x, y, 1, 0));
        perps.push(PerpLine::new(x, y, 0, 1));
    }
    perps
}

fn assert_gather_and_apply_match_accessor_reference<T: ReconSample + core::fmt::Debug + Eq>(
    mut direct: CurrentFrameWorkspace<T>,
    mut reference: CurrentFrameWorkspace<T>,
    bit_depth: BitDepth,
) {
    let plane = PlaneId::Y;
    let max_sample = bit_depth.max_sample();
    splat_asymmetric(&mut direct, plane, max_sample);
    splat_asymmetric(&mut reference, plane, max_sample);
    let (width, height) = coded_plane_dimensions(&direct, plane).unwrap();

    for perp in edge_and_corner_perps(width, height) {
        let got = with_plane_ctx(&mut direct, plane, |ctx| gather_line(ctx, perp));
        assert_eq!(
            got.to_vec(),
            reference_gather(&reference, plane, perp),
            "gather at ({}, {}) d=({}, {})",
            perp.x,
            perp.y,
            perp.dx,
            perp.dy
        );
    }

    let params = DeblockSampleFilter {
        boundary: GATHER_HALF,
        q_thr: 60,
        max_width_neg: 4,
        max_width_pos: 4,
        q_thresh_mult: 25,
        w_mult_neg: 28,
        w_mult_pos: 28,
        prev_lossless: false,
        curr_lossless: false,
        bit_depth,
    };
    for &(x, y, dx, dy) in &[
        (GATHER_HALF, 2usize, 1usize, 0usize),
        (width / 2, height / 2, 1, 0),
        (width / 2, height / 2, 0, 1),
        (width - GATHER_HALF, height - 3, 1, 0),
        (4, GATHER_HALF, 0, 1),
    ] {
        let perp = PerpLine::new(x, y, dx, dy);
        with_plane_ctx(&mut direct, plane, |ctx| {
            apply_sample_filter(ctx, perp, params).unwrap();
        });
        reference_apply(&mut reference, plane, perp, params);
    }

    let batched_params = [
        params,
        DeblockSampleFilter {
            max_width_neg: 2,
            max_width_pos: 4,
            prev_lossless: true,
            ..params
        },
        DeblockSampleFilter {
            max_width_neg: 4,
            max_width_pos: 2,
            curr_lossless: true,
            ..params
        },
        DeblockSampleFilter {
            prev_lossless: true,
            curr_lossless: true,
            ..params
        },
    ];
    for params in batched_params {
        for &(x, y, dx, dy, lanes) in &[
            (16usize, 4usize, 1usize, 0usize, MI_SIZE),
            (4, 11, 0, 1, MI_SIZE),
            (16, 12, 1, 0, 2),
            (20, 11, 0, 1, 3),
        ] {
            let perp = PerpLine::new(x, y, dx, dy);
            with_plane_ctx(&mut direct, plane, |ctx| {
                apply_edge_samples(ctx, perp, lanes, params).unwrap();
            });
            for lane in 0..lanes {
                reference_apply(
                    &mut reference,
                    plane,
                    PerpLine::new(x + dy * lane, y + dx * lane, dx, dy),
                    params,
                );
            }
        }
    }
    assert_eq!(
        direct.samples(plane).unwrap(),
        reference.samples(plane).unwrap(),
        "direct-slice apply must match the accessor-based reference"
    );
}

#[test]
fn gather_and_apply_match_accessor_reference_8bit() {
    assert_gather_and_apply_match_accessor_reference(
        yuv420_workspace(34, 22, 0),
        yuv420_workspace(34, 22, 0),
        BitDepth::Eight,
    );
}

#[test]
fn gather_and_apply_match_accessor_reference_10bit() {
    assert_gather_and_apply_match_accessor_reference(
        yuv420_workspace_10bit(34, 22, 0),
        yuv420_workspace_10bit(34, 22, 0),
        BitDepth::Ten,
    );
}

#[test]
fn strength_cache_matches_direct_computation() {
    for &bit_depth in &[BitDepth::Eight, BitDepth::Ten] {
        for &(quant_delta, df_delta_q) in &[(0i32, 0i32), (-6, 3), (12, -2)] {
            let cache = StrengthCache::new(quant_delta, df_delta_q, bit_depth);
            for qindex in (0u32..=300).chain([301, 302, 303, 304, 1000, u32::MAX]) {
                let direct = adaptive_strength(
                    deblock_level(qindex, quant_delta, df_delta_q, bit_depth),
                    bit_depth,
                );
                assert_eq!(cache.get(qindex), direct, "first lookup qindex={qindex}");
                assert_eq!(cache.get(qindex), direct, "cached lookup qindex={qindex}");
            }
        }
    }
}

#[test]
fn q_clamped_zero_delta_matches_spec() {
    for q in [0u32, 1, 100, 255] {
        assert_eq!(q_clamped(q, 0, BitDepth::Eight), q, "q_clamped({q}, 0)");
    }
}

#[test]
fn adaptive_strength_for_lvl_100_8bit() {
    let (q_thr, side) = adaptive_strength(100, BitDepth::Eight);
    assert_eq!(side, 1, "side threshold for lvl 100 (8-bit)");
    assert!(q_thr > 0, "qThr must be positive for a nonzero level");
}

#[test]
fn combine_strengths_averages_then_maxes() {
    assert_eq!(
        combine_strengths(3, 5, 2, 4),
        ((3 + 5 + 1) >> 1, (2 + 4 + 1) >> 1)
    );
    assert_eq!(combine_strengths(0, 5, 0, 4), (5, 4));
    assert_eq!(combine_strengths(3, 0, 2, 0), (3, 2));
}

#[test]
fn chroma_plane_pass_uses_yuv422_subsampling() {
    let pass = PlanePass::active(
        1,
        0,
        filter([false, false, true, false]),
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
        PixelFormat::Yuv422,
        &(0..1),
    )
    .unwrap();
    assert_eq!(pass.plane_sub_x, 1);
    assert_eq!(pass.plane_sub_y, 0);
    assert_eq!(pass.row_step, 1);
}

#[test]
fn empty_apply_pattern_is_a_no_op() {
    let mut workspace = yuv420_workspace(64, 64, 100);
    deblock_through_live_source(
        &mut workspace,
        &[],
        16,
        16,
        filter([false; 4]),
        None,
        false,
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
    )
    .unwrap();
    assert!(
        workspace
            .samples(PlaneId::Y)
            .unwrap()
            .iter()
            .all(|&s| s == 100),
        "no-op deblock leaves the workspace untouched"
    );
}

#[test]
fn unchanged_border_taps_do_not_require_in_frame_write_coordinates() {
    let mut workspace = yuv420_workspace(16, 16, 100);
    with_plane_ctx(&mut workspace, PlaneId::Y, |ctx| {
        apply_sample_filter(
            ctx,
            PerpLine::new(4, 0, 1, 0),
            DeblockSampleFilter {
                boundary: GATHER_HALF,
                q_thr: 1,
                max_width_neg: GATHER_HALF,
                max_width_pos: GATHER_HALF,
                q_thresh_mult: 1,
                w_mult_neg: 1,
                w_mult_pos: 1,
                prev_lossless: true,
                curr_lossless: true,
                bit_depth: BitDepth::Eight,
            },
        )
        .unwrap();
    });
}

#[test]
fn partial_edge_lanes_match_the_in_frame_part_of_a_complete_edge() {
    for perp in [PerpLine::new(8, 12, 1, 0), PerpLine::new(16, 8, 0, 1)] {
        let run = |width, height| {
            let mut workspace = yuv420_workspace(width, height, 100);
            for y in 0..height {
                for x in 0..width {
                    if (perp.dx == 1 && x >= perp.x) || (perp.dy == 1 && y >= perp.y) {
                        workspace
                            .set_reconstructed_sample(PlaneId::Y, x, y, 108)
                            .unwrap();
                    }
                }
            }
            with_plane_ctx(&mut workspace, PlaneId::Y, |ctx| {
                apply_edge_samples(
                    ctx,
                    perp,
                    MI_SIZE,
                    DeblockSampleFilter {
                        boundary: GATHER_HALF,
                        q_thr: 100,
                        max_width_neg: 2,
                        max_width_pos: 2,
                        q_thresh_mult: Q_THRESH_MULTS[1],
                        w_mult_neg: W_MULT[1],
                        w_mult_pos: W_MULT[1],
                        prev_lossless: false,
                        curr_lossless: false,
                        bit_depth: BitDepth::Eight,
                    },
                )
                .unwrap();
            });
            workspace
        };
        let complete = run(20, 16);
        let partial = run(18, 14);
        assert_ne!(
            partial
                .reconstructed_sample(PlaneId::Y, perp.x, perp.y)
                .unwrap(),
            108
        );
        for y in 0..14 {
            for x in 0..18 {
                assert_eq!(
                    partial.reconstructed_sample(PlaneId::Y, x, y),
                    complete.reconstructed_sample(PlaneId::Y, x, y),
                );
            }
        }
    }
}

#[test]
fn deblock_bounds_use_coded_plane_storage_for_partial_edge_frame() {
    let workspace = yuv420_workspace(18, 14, 100);
    assert_eq!(
        coded_plane_dimensions(&workspace, PlaneId::Y).unwrap(),
        (18, 14)
    );
    assert_eq!(
        coded_plane_dimensions(&workspace, PlaneId::U).unwrap(),
        (9, 7)
    );
    assert_eq!(
        coded_plane_dimensions(&workspace, PlaneId::V).unwrap(),
        (9, 7)
    );
}

#[test]
fn mi_grid_covers_decoded_blocks() {
    let blocks = [DeblockBlock {
        r: 0,
        c: 0,
        prediction: prediction(0, 0, 3),
        n4w: 8,
        n4h: 8,
        tx: 3,
        sub_pu_size: None,
        qindex: 100,
        skip: false,
        lossless: true,
    }];
    let storage = build_mi_grid(&blocks, 16, 16, &mut DeblockGridStorage::default()).unwrap();
    let grid = MiGrid::new(&storage, None, &blocks, &[]);
    assert!(grid.cell::<0>(0, 0).is_some(), "top-left MI is covered");
    assert!(
        grid.cell::<0>(0, 0).is_some_and(|info| info.lossless),
        "MI records preserve per-segment lossless state"
    );
    assert!(
        grid.cell::<0>(7, 7).is_some(),
        "bottom-right of the 8x8 footprint is covered"
    );
    assert!(
        grid.cell::<0>(8, 8).is_none(),
        "an MI outside the block is uncovered"
    );
    let info = grid.cell::<0>(0, 0).unwrap();
    assert_eq!((info.r, info.c), (0, 0));
    assert_eq!(info.tx, 3, "luma tx index");
}

#[test]
fn ordinary_chroma_overlay_replaces_full_block_metadata() {
    let luma = [DeblockBlock {
        r: 0,
        c: 0,
        prediction: prediction(0, 0, 0),
        n4w: 4,
        n4h: 2,
        tx: 0,
        sub_pu_size: None,
        qindex: 1,
        skip: true,
        lossless: false,
    }];
    let ordinary = DeblockBlock {
        r: 0,
        c: 2,
        prediction: prediction(7, 7, 0),
        n4w: 2,
        n4h: 2,
        tx: 5,
        sub_pu_size: Some(DeblockSubPuSize::new(4, 8)),
        qindex: 255,
        skip: false,
        lossless: true,
    };
    let base = build_mi_grid(&luma, 8, 8, &mut DeblockGridStorage::default()).unwrap();
    let chroma = vec![ordinary];
    let storage = overlay_mi_grid(
        &chroma,
        (8, 8),
        (1, 1),
        &mut DeblockGridStorage::default().chroma,
    )
    .unwrap();
    let grid = MiGrid::new(&base, Some(&storage), &luma, &chroma);

    let info = grid.cell::<1>(1, 3).unwrap();
    assert_eq!((info.prediction.base_r, info.prediction.base_c), (7, 7));
    assert_eq!((info.r, info.c), (0, 2));
    assert_eq!(info.tx, 5);
    assert_eq!(info.sub_pu_size, Some(DeblockSubPuSize::new(4, 8)));
    assert_eq!(info.qindex, 255);
    assert!(!info.skip);
    assert!(info.lossless);
}

#[test]
fn ordinary_chroma_transform_record_keeps_scaled_prediction_origin() {
    let record = crate::filters::wienerns_lr::chroma_transform_deblock_block(
        8,
        12,
        3,
        None,
        (1, 1),
        77,
        false,
    )
    .unwrap();
    assert_eq!((record.r, record.c), (6, 4));
    assert_eq!((record.prediction.base_r, record.prediction.base_c), (6, 4));

    let luma = deblock_blocks(16, 16);
    let base = build_mi_grid(&luma, 16, 16, &mut DeblockGridStorage::default()).unwrap();
    let chroma = vec![record];
    let storage = overlay_mi_grid(
        &chroma,
        (16, 16),
        (1, 1),
        &mut DeblockGridStorage::default().chroma,
    )
    .unwrap();
    let grid = MiGrid::new(&base, Some(&storage), &luma, &chroma);
    let info = grid.cell::<1>(6, 4).unwrap();
    assert_eq!((info.prediction.base_r, info.prediction.base_c), (6, 4));
    assert_eq!((info.r, info.c), (6, 4));
    assert_eq!(info.qindex, 77);
}

#[test]
fn skip_suppresses_internal_tx_edge_filtering() {
    let mut skipped = yuv420_workspace(64, 16, 100);
    fill_rect(&mut skipped, PlaneId::Y, 20..64, 0..16, 108);
    with_plane_ctx(&mut skipped, PlaneId::Y, |ctx| {
        deblock_filter_edge(
            ctx,
            &edge_test_grid(true),
            EdgeContext {
                row: 0,
                col: 5,
                plane_sub_x: 0,
                plane_sub_y: 0,
                allow_df_sub_pu: false,
                tile_edge: false,
            },
            false,
            &StrengthCache::new(0, 0, BitDepth::Eight),
        )
        .unwrap();
    });
    assert_eq!(
        skipped.reconstructed_sample(PlaneId::Y, 19, 0).unwrap(),
        100,
        "skipped internal edge leaves the previous tap unchanged"
    );
    assert_eq!(
        skipped.reconstructed_sample(PlaneId::Y, 20, 0).unwrap(),
        108,
        "skipped internal edge leaves the current tap unchanged"
    );

    let mut coded = yuv420_workspace(64, 16, 100);
    fill_rect(&mut coded, PlaneId::Y, 20..64, 0..16, 108);
    with_plane_ctx(&mut coded, PlaneId::Y, |ctx| {
        deblock_filter_edge(
            ctx,
            &edge_test_grid(false),
            EdgeContext {
                row: 0,
                col: 5,
                plane_sub_x: 0,
                plane_sub_y: 0,
                allow_df_sub_pu: false,
                tile_edge: false,
            },
            false,
            &StrengthCache::new(0, 0, BitDepth::Eight),
        )
        .unwrap();
    });
    assert_smoothed_step(
        coded.reconstructed_sample(PlaneId::Y, 19, 0).unwrap(),
        coded.reconstructed_sample(PlaneId::Y, 20, 0).unwrap(),
        "coded internal edge still filters",
    );
}

#[test]
fn tile_boundary_filtering_obeys_sequence_flag() {
    let run = |disable_loopfilters_across_tiles| {
        let mut workspace = yuv420_workspace(64, 16, 100);
        fill_rect(&mut workspace, PlaneId::Y, 20..64, 0..16, 108);
        with_plane_ctx(&mut workspace, PlaneId::Y, |ctx| {
            deblock_filter_edge(
                ctx,
                &edge_test_grid(false),
                EdgeContext {
                    row: 0,
                    col: 5,
                    plane_sub_x: 0,
                    plane_sub_y: 0,
                    allow_df_sub_pu: false,
                    tile_edge: true,
                },
                disable_loopfilters_across_tiles,
                &StrengthCache::new(0, 0, BitDepth::Eight),
            )
            .unwrap();
        });
        workspace
    };

    let disabled = run(true);
    assert_eq!(disabled.reconstructed_sample(PlaneId::Y, 19, 0), Ok(100));
    assert_eq!(disabled.reconstructed_sample(PlaneId::Y, 20, 0), Ok(108));

    let enabled = run(false);
    assert_smoothed_step(
        enabled.reconstructed_sample(PlaneId::Y, 19, 0).unwrap(),
        enabled.reconstructed_sample(PlaneId::Y, 20, 0).unwrap(),
        "tile edge filters when cross-tile loop filtering is enabled",
    );
}

#[test]
fn allow_df_sub_pu_gates_prediction_boundary_filtering() {
    let grid = edge_test_grid_with_metadata(true, true);
    let run = |allow_df_sub_pu| {
        let mut workspace = yuv420_workspace(64, 16, 100);
        fill_rect(&mut workspace, PlaneId::Y, 20..64, 0..16, 108);
        with_plane_ctx(&mut workspace, PlaneId::Y, |ctx| {
            deblock_filter_edge(
                ctx,
                &grid,
                EdgeContext {
                    row: 0,
                    col: 5,
                    plane_sub_x: 0,
                    plane_sub_y: 0,
                    allow_df_sub_pu,
                    tile_edge: false,
                },
                false,
                &StrengthCache::new(0, 0, BitDepth::Eight),
            )
            .unwrap();
        });
        workspace
    };

    let disabled = run(false);
    assert_eq!(disabled.reconstructed_sample(PlaneId::Y, 19, 0), Ok(100));
    assert_eq!(disabled.reconstructed_sample(PlaneId::Y, 20, 0), Ok(108));

    let enabled = run(true);
    assert_smoothed_step(
        enabled.reconstructed_sample(PlaneId::Y, 19, 0).unwrap(),
        enabled.reconstructed_sample(PlaneId::Y, 20, 0).unwrap(),
        "allow_df_sub_pu enables the prediction boundary",
    );
}

#[test]
fn luma_vertical_pass_filters_the_x64_block_edge() {
    let mut ws = yuv420_workspace(128, 64, 100);
    fill_rect(&mut ws, PlaneId::Y, 64..128, 0..64, 108);
    let blocks = deblock_blocks(16, 32);
    run_deblock(&mut ws, &blocks, 16, 32, [true, false, false, false]);
    let at = |x, y| ws.reconstructed_sample(PlaneId::Y, x, y).unwrap();
    assert_eq!(at(10, 32), 100, "left interior untouched");
    assert_eq!(at(120, 32), 108, "right interior untouched");
    assert_eq!(at(31, 32), 100, "x=32 within-region edge untouched");
    assert_eq!(at(32, 32), 100, "x=32 within-region edge untouched");
    assert_eq!(at(95, 32), 108, "x=96 within-region edge untouched");
    assert_eq!(at(96, 32), 108, "x=96 within-region edge untouched");
    assert_smoothed_step(
        at(63, 32),
        at(64, 32),
        "luma-vertical pass must change the x=64 edge",
    );
}

#[test]
fn luma_horizontal_pass_filters_the_y64_superblock_edge() {
    let mut ws = yuv420_workspace(128, 128, 100);
    fill_rect(&mut ws, PlaneId::Y, 0..128, 64..128, 108);
    let blocks = deblock_blocks(32, 32);
    run_deblock(&mut ws, &blocks, 32, 32, [false, true, false, false]);
    let at = |x, y| ws.reconstructed_sample(PlaneId::Y, x, y).unwrap();
    assert_eq!(at(64, 10), 100, "top interior untouched");
    assert_eq!(at(64, 120), 108, "bottom interior untouched");
    assert_eq!(at(64, 31), 100, "y=32 within-region edge untouched");
    assert_eq!(at(64, 96), 108, "y=96 within-region edge untouched");
    assert_smoothed_step(
        at(64, 63),
        at(64, 64),
        "luma-horizontal sbEdge pass must change the y=64 edge",
    );
    assert_eq!(
        at(64, 59),
        100,
        "sbEdge caps the upward extent (row 59 unchanged)"
    );
}

#[test]
fn chroma_pass_filters_the_chroma_block_edge() {
    let mut ws = yuv420_workspace(128, 64, 100);
    fill_rect(&mut ws, PlaneId::U, 32..64, 0..32, 108);
    let blocks = deblock_blocks(16, 32);
    run_deblock(&mut ws, &blocks, 16, 32, [false, false, true, false]);
    let u = |x, y| ws.reconstructed_sample(PlaneId::U, x, y).unwrap();
    assert_eq!(u(8, 16), 100, "left chroma interior untouched");
    assert_eq!(u(60, 16), 108, "right chroma interior untouched");
    assert_smoothed_step(
        u(31, 16),
        u(32, 16),
        "chroma pass must change the chroma x=32 edge",
    );
    assert_eq!(
        ws.reconstructed_sample(PlaneId::V, 31, 16).unwrap(),
        100,
        "V plane untouched (apply[3] == false)"
    );
}

#[test]
fn chroma_pass_uses_4x4_tx_for_sub8_luma_records() {
    let mut ws = yuv420_workspace(8, 16, 100);
    fill_rect(&mut ws, PlaneId::U, 0..4, 4..8, 108);
    let block = |r| DeblockBlock {
        r: r as u16,
        c: 0,
        prediction: prediction(r, 0, 0),
        n4w: 2,
        n4h: 2,
        tx: 0,
        sub_pu_size: None,
        qindex: 100,
        skip: false,
        lossless: false,
    };
    run_deblock(
        &mut ws,
        &[block(0), block(2)],
        4,
        2,
        [false, false, true, false],
    );
    assert_smoothed_step(
        ws.reconstructed_sample(PlaneId::U, 1, 3).unwrap(),
        ws.reconstructed_sample(PlaneId::U, 1, 4).unwrap(),
        "sub-8x8 luma records still have a 4x4 chroma transform",
    );
}

#[test]
fn streamed_facts_direct_paint_drops_records_and_matches_full_frame_oracle() {
    let (mi_rows, mi_cols) = (192, 32);
    let (width, height) = (mi_cols * MI_SIZE, mi_rows * MI_SIZE);
    let mut blocks = Vec::new();
    let mut chroma = Vec::new();
    let mut r = 0;
    let mut idx = 0usize;
    while r < mi_rows {
        let h = if r == 124 { 8 } else { 4 };
        let h = h.min(mi_rows - r);
        let mut c = 0;
        while c < mi_cols {
            let w = if (r / 4 + c / 4) % 2 == 0 { 4 } else { 8 };
            let w = w.min(mi_cols - c);
            let tx = match (w, h) {
                (4, 4) => 2,
                (8, 4) => 10,
                (4, 8) => 9,
                _ => 3,
            };
            let block = DeblockBlock {
                r: r as u16,
                c: c as u16,
                n4w: w as u8,
                n4h: h as u8,
                tx,
                skip: idx.is_multiple_of(5),
                lossless: idx.is_multiple_of(17),
                qindex: 90 + ((idx * 13) % 120) as u16,
                prediction: prediction(r, c, tx as usize),
                sub_pu_size: None,
            };
            blocks.push(block);
            chroma.push(DeblockBlock {
                qindex: 80 + ((idx * 17) % 110) as u16,
                ..block
            });
            c += w;
            idx += 1;
        }
        r += h;
    }

    let params = filter([true; 4]);
    let mut expected = patterned_yuv420_workspace(width, height);
    let luma_facts = plane_facts(&blocks, None, (mi_rows, mi_cols));
    let chroma_facts = plane_facts(&blocks, Some(&chroma), (mi_rows, mi_cols));
    let mut dummy_storage = DeblockGridStorage::default();
    let dummy_base = MiGridStorage::new(mi_cols, &mut dummy_storage);
    for (plane, facts) in [(0, &luma_facts), (1, &chroma_facts), (2, &chroma_facts)] {
        let plane_id = plane_index_to_id(plane);
        let grid = MiGrid {
            facts: Some(facts),
            ..MiGrid::new(&dummy_base, None, &blocks, &chroma)
        };
        with_plane_band(&mut expected, plane_id, |band| {
            let mut edges = PassEdges::default();
            for pass in [0, 1] {
                let plane_pass = PlanePass::active(
                    plane,
                    pass,
                    params,
                    DeblockQuantDeltas::ZERO,
                    BitDepth::Eight,
                    PixelFormat::Yuv420,
                    &(0..mi_rows),
                )
                .unwrap();
                let geometry = PassGeometry {
                    mi_rows,
                    mi_cols,
                    tile_starts: None,
                    disable_loopfilters_across_tiles: false,
                    width: band.width,
                    height: band.height,
                };
                crate::test_support::with_auto_backend!(backend => {
                    edges.build(backend, &grid, &plane_pass, &geometry).unwrap();
                    let mut ctx = PlaneCtx::new(band).unwrap();
                    if pass == 0 {
                        edges.apply::<u8, 0>(backend, &mut ctx, BitDepth::Eight).unwrap();
                    } else {
                        edges.apply::<u8, 1>(backend, &mut ctx, BitDepth::Eight).unwrap();
                    }
                });
            }
        });
    }

    let mut batch_ws = patterned_yuv420_workspace(width, height);
    let mut batch_source = source_from_workspace(&mut batch_ws);
    let mut batch_plan = FrameDeblock::prepare(
        &blocks,
        &chroma,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        batch_plan
            .advance_source(backend, &mut batch_source, mi_rows, BitDepth::Eight)
            .unwrap();
    });
    copy_rows_to_workspace(&mut batch_source, &mut batch_ws);
    assert_workspace_samples_eq(&batch_ws, &expected);

    let mut streamed_ws = patterned_yuv420_workspace(width, height);
    let mut streamed_source = source_from_workspace(&mut streamed_ws);
    let mut streamed_plan = FrameDeblock::prepare(
        &[],
        &[],
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    streamed_plan.arm_streamed_facts().unwrap();
    let mut max_retained_luma = 0usize;
    let mut max_retained_chroma = 0usize;
    for sb_row in 0..(mi_rows / 16) {
        let row_start = sb_row * 16;
        let row_end = row_start + 16;
        let mut luma_part: Vec<_> = blocks
            .iter()
            .copied()
            .filter(|b| (b.r as usize) >= row_start && (b.r as usize) < row_end)
            .collect();
        let mut chroma_part: Vec<_> = chroma
            .iter()
            .copied()
            .filter(|b| (b.r as usize) >= row_start && (b.r as usize) < row_end)
            .collect();
        streamed_plan.append_records(&mut luma_part, &mut chroma_part);
        let advance = if row_end == mi_rows {
            mi_rows
        } else {
            row_end - 6
        };
        crate::test_support::with_auto_backend!(backend => {
            streamed_plan
                .advance_source(backend, &mut streamed_source, advance, BitDepth::Eight)
                .unwrap();
        });
        max_retained_luma = max_retained_luma.max(streamed_plan.records.blocks.len());
        max_retained_chroma = max_retained_chroma.max(streamed_plan.records.chroma.len());
    }
    copy_rows_to_workspace(&mut streamed_source, &mut streamed_ws);
    assert_workspace_samples_eq(&streamed_ws, &expected);
    assert_eq!(
        max_retained_luma, 0,
        "streamed mode with armed facts should retain zero blocks when allow_df_sub_pu is false"
    );
    assert_eq!(
        max_retained_chroma, 0,
        "streamed mode with armed facts should retain zero chroma blocks when allow_df_sub_pu is false"
    );
}

#[test]
fn mi_grid_storage_allocates_lazily_only_when_sub_pu_block_arrives() {
    let (mi_rows, mi_cols) = (160, 32);
    let (width, height) = (mi_cols * MI_SIZE, mi_rows * MI_SIZE);
    let mut params = filter([true; 4]);
    params.allow_df_sub_pu = true;

    let plain_blocks = deblock_blocks(mi_rows, mi_cols);
    let mut ws_plain = patterned_yuv420_workspace(width, height);
    let mut source_plain = source_from_workspace(&mut ws_plain);
    let mut plan_plain = FrameDeblock::prepare(
        &plain_blocks,
        &plain_blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        plan_plain
            .advance_source(backend, &mut source_plain, mi_rows, BitDepth::Eight)
            .unwrap();
    });
    assert_eq!(plan_plain.grid.cells.capacity(), 0);
    assert_eq!(
        plan_plain
            .chroma
            .as_ref()
            .map_or(0, |grid| grid.cells.capacity()),
        0
    );

    let mut sub_pu_blocks = plain_blocks.clone();
    for block in &mut sub_pu_blocks {
        if block.r >= 96 && block.c < 16 {
            block.sub_pu_size = Some(DeblockSubPuSize::square(8));
        }
    }
    let mut expected_ws = patterned_yuv420_workspace(width, height);
    let mut expected_source = source_from_workspace(&mut expected_ws);
    let mut expected_plan = FrameDeblock::prepare(
        &sub_pu_blocks,
        &sub_pu_blocks,
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        expected_plan
            .advance_source(backend, &mut expected_source, mi_rows, BitDepth::Eight)
            .unwrap();
    });
    copy_rows_to_workspace(&mut expected_source, &mut expected_ws);

    let mut streamed_ws = patterned_yuv420_workspace(width, height);
    let mut streamed_source = source_from_workspace(&mut streamed_ws);
    let mut streamed_plan = FrameDeblock::prepare(
        &[],
        &[],
        mi_rows,
        mi_cols,
        params,
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    streamed_plan.arm_streamed_facts().unwrap();
    for sb_row in 0..(mi_rows / 16) {
        let row_start = sb_row * 16;
        let row_end = row_start + 16;
        let mut luma_part: Vec<_> = sub_pu_blocks
            .iter()
            .copied()
            .filter(|b| (b.r as usize) >= row_start && (b.r as usize) < row_end)
            .collect();
        let mut chroma_part = luma_part.clone();
        streamed_plan.append_records(&mut luma_part, &mut chroma_part);
        let advance = if row_end == mi_rows {
            mi_rows
        } else {
            row_end - 6
        };
        crate::test_support::with_auto_backend!(backend => {
            streamed_plan
                .advance_source(backend, &mut streamed_source, advance, BitDepth::Eight)
                .unwrap();
        });
        if row_start < 96 {
            assert_eq!(streamed_plan.grid.cells.capacity(), 0);
        } else {
            assert!(streamed_plan.grid.cells.capacity() > 0);
        }
    }
    copy_rows_to_workspace(&mut streamed_source, &mut streamed_ws);
    assert_workspace_samples_eq(&streamed_ws, &expected_ws);
}

#[test]
fn streamed_deblock_populates_lossless_block_grid_identically_to_full_frame() {
    let (mi_rows, mi_cols) = (80, 32);
    let (width, height) = (mi_cols * MI_SIZE, mi_rows * MI_SIZE);
    let mut luma_blocks = deblock_blocks(mi_rows, mi_cols);
    let mut chroma_blocks = deblock_blocks(mi_rows, mi_cols);
    for (i, block) in luma_blocks.iter_mut().enumerate() {
        block.lossless = i % 7 == 0;
    }
    for (i, block) in chroma_blocks.iter_mut().enumerate() {
        block.lossless = i % 11 == 0;
    }
    let expected = crate::filters::lossless::LosslessBlockGrid::from_deblock_blocks(
        mi_rows,
        mi_cols,
        &luma_blocks,
        &chroma_blocks,
    )
    .unwrap();

    let mut plan = FrameDeblock::prepare(
        &[],
        &[],
        mi_rows,
        mi_cols,
        filter([true; 4]),
        None,
        false,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
    .unwrap();
    plan.enable_lossless_grid(Default::default()).unwrap();
    plan.arm_streamed_facts().unwrap();
    let mut ws = patterned_yuv420_workspace(width, height);
    let mut source = source_from_workspace(&mut ws);
    for sb_row in 0..(mi_rows / 16) {
        let row_start = sb_row * 16;
        let row_end = row_start + 16;
        let mut luma_part: Vec<_> = luma_blocks
            .iter()
            .copied()
            .filter(|b| (b.r as usize) >= row_start && (b.r as usize) < row_end)
            .collect();
        let mut chroma_part: Vec<_> = chroma_blocks
            .iter()
            .copied()
            .filter(|b| (b.r as usize) >= row_start && (b.r as usize) < row_end)
            .collect();
        plan.append_records(&mut luma_part, &mut chroma_part);
        let advance = if row_end == mi_rows {
            mi_rows
        } else {
            row_end - 6
        };
        crate::test_support::with_auto_backend!(backend => {
            plan.advance_source(backend, &mut source, advance, BitDepth::Eight)
                .unwrap();
        });
    }
    let actual = plan.take_lossless_grid().expect("streamed lossless grid");
    assert_eq!(actual, expected);
    assert!(actual.cdef_luma_lossless(luma_blocks[0].r as usize, luma_blocks[0].c as usize));
    assert!(!actual.cdef_luma_lossless(luma_blocks[1].r as usize, luma_blocks[1].c as usize));
    assert!(actual.cdef_chroma_lossless(chroma_blocks[0].r as usize, chroma_blocks[0].c as usize));
    assert!(!actual.cdef_chroma_lossless(chroma_blocks[1].r as usize, chroma_blocks[1].c as usize));
    assert!(plan.records.blocks.is_empty());
    assert!(plan.records.chroma.is_empty());
}
