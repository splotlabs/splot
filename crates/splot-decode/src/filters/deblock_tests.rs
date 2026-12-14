// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Table-driven unit tests for AV2 § 7.17 deblocking orchestration.

use super::*;
use crate::test_support::{copy_rows_to_workspace, frontier_rows};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{DeblockingFilterParams, FrameSize, TileInfo, parse_tile_info};
use splot_core::headers::sequence::{LevelIdx, SequenceHeader, Tier};
use splot_core::span::ByteOffset;
use splot_core::tile::TileParams;
use splot_recon::{DecodedFrameInfo, OutputIndex, PixelFormat, PlaneRect, PlaneSize};

pub(super) const fn prediction(r: usize, c: usize, tx: usize) -> DeblockPredictionUnit {
    DeblockPredictionUnit::new(r, c, tx)
}

pub(super) fn coded_plane_dimensions<T: ReconSample>(
    ws: &CurrentFrameWorkspace<T>,
    plane: PlaneId,
) -> Option<(usize, usize)> {
    let size = ws.plane(plane).ok()?.storage_size();
    Some((size.width(), size.height()))
}

pub(super) fn with_plane_ctx<T: ReconSample, R>(
    ws: &mut CurrentFrameWorkspace<T>,
    plane: PlaneId,
    f: impl FnOnce(&mut PlaneCtx<'_, T>) -> R,
) -> R {
    let (width, height) = coded_plane_dimensions(ws, plane).unwrap();
    let mut views = ws.planes_mut().unwrap();
    let view = views[plane.index()].as_mut().unwrap();
    let stride = view.stride_samples();
    let mut ctx = PlaneCtx::new(view.samples_mut(), stride, width, height, 0, height).unwrap();
    f(&mut ctx)
}

pub(super) fn deblock_blocks(mi_rows: usize, mi_cols: usize) -> Vec<DeblockBlock> {
    tile_blocks(mi_rows, mi_cols, 8, 3, 100, false)
}

fn make_ws<T: ReconSample>(
    width: usize,
    height: usize,
    depth: BitDepth,
    fmt: PixelFormat,
) -> CurrentFrameWorkspace<T> {
    let size = PlaneSize::new(width, height).unwrap();
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        fmt,
        size,
        PlaneRect::new(0, 0, width, height).unwrap(),
    )
    .unwrap();
    let mut ws = CurrentFrameWorkspace::new(info, T::default()).unwrap();
    let max = usize::from(depth.max_sample());
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let Ok(plane_ref) = ws.plane(plane) else {
            continue;
        };
        let storage = plane_ref.storage_size();
        for y in 0..storage.height() {
            for x in 0..storage.width() {
                let block_step = if (x / 8 + y / 8) % 2 == 0 { 40 } else { 90 };
                let val = (block_step + (x * 3 + y * 5) % 13).min(max) as u16;
                ws.set_reconstructed_sample(plane, x, y, T::try_from_u16(val).unwrap())
                    .unwrap();
            }
        }
    }
    ws
}

fn tile_blocks(
    mi_rows: usize,
    mi_cols: usize,
    n4: usize,
    tx: u8,
    qindex: u16,
    lossless: bool,
) -> Vec<DeblockBlock> {
    let mut out = Vec::new();
    for r in (0..mi_rows).step_by(n4) {
        for c in (0..mi_cols).step_by(n4) {
            out.push(DeblockBlock {
                r: r as u16,
                c: c as u16,
                n4w: n4.min(mi_cols - c) as u8,
                n4h: n4.min(mi_rows - r) as u8,
                tx,
                skip: false,
                lossless,
                qindex,
                prediction: DeblockPredictionUnit::new(r, c, usize::from(tx)),
                sub_pu_size: None,
            });
        }
    }
    out
}

const fn full_filter(apply: [bool; 4], df_delta_q: [i32; 4]) -> DeblockingFilterParams {
    DeblockingFilterParams::new(apply, [false; 4], df_delta_q)
}

fn deblock_in_sections<T: ReconSample>(
    ws: &mut CurrentFrameWorkspace<T>,
    blocks: &[DeblockBlock],
    chroma: &[DeblockBlock],
    filter: DeblockingFilterParams,
    tile_info: Option<&TileInfo>,
    disable_across_tiles: bool,
    step_mi: usize,
) {
    let info = ws.info();
    let mi_rows = info.storage_luma_size().height() / MI_SIZE;
    let mi_cols = info.storage_luma_size().width() / MI_SIZE;
    let sub = (
        usize::from(info.pixel_format().subsampling_x()),
        usize::from(info.pixel_format().subsampling_y()),
    );
    let mut grids = DeblockGridStorage::default();
    let Some(mut plan) = FrameDeblock::prepare(
        blocks,
        chroma,
        mi_rows,
        mi_cols,
        filter,
        tile_info,
        disable_across_tiles,
        DeblockQuantDeltas::ZERO,
        sub,
        &mut grids,
    ) else {
        return;
    };
    let replacement = CurrentFrameWorkspace::<T>::new(info, T::default()).unwrap();
    let (_progress, mut frontier) = frontier_rows(core::mem::replace(ws, replacement));
    let mut row = step_mi;
    while row < mi_rows {
        crate::test_support::with_auto_backend!(backend => {
            plan.advance_source(backend, &mut frontier, row, info.bit_depth())
        })
        .unwrap();
        row += step_mi;
    }
    crate::test_support::with_auto_backend!(backend => {
        plan.advance_source(backend, &mut frontier, mi_rows, info.bit_depth())
    })
    .unwrap();
    assert_eq!(plan.final_luma_rows(sub.1), mi_rows * MI_SIZE);
    let _ = plan.finish();
    copy_rows_to_workspace(&mut frontier, ws);
}

#[test]
fn sectioned_deblock_matches_whole_frame_across_depths_and_formats() {
    for (fmt, depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv422, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Eight),
    ] {
        let mut whole = make_ws::<u8>(64, 64, depth, fmt);
        let mut sectioned = make_ws::<u8>(64, 64, depth, fmt);
        let luma = tile_blocks(16, 16, 2, 1, 140, false);
        let chroma = tile_blocks(16, 16, 2, 1, 140, false);
        let filter = full_filter([true; 4], [0, 0, 2, -2]);
        deblock_in_sections(&mut whole, &luma, &chroma, filter, None, false, 16);
        deblock_in_sections(&mut sectioned, &luma, &chroma, filter, None, false, 4);
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            assert_eq!(
                whole.plane(plane).unwrap().samples(),
                sectioned.plane(plane).unwrap().samples()
            );
        }
    }
    let mut whole10 = make_ws::<u16>(64, 64, BitDepth::Ten, PixelFormat::Yuv420);
    let mut sec10 = make_ws::<u16>(64, 64, BitDepth::Ten, PixelFormat::Yuv420);
    let luma = tile_blocks(16, 16, 2, 1, 200, false);
    let chroma = tile_blocks(16, 16, 2, 1, 200, false);
    let filter = full_filter([true; 4], [0; 4]);
    deblock_in_sections(&mut whole10, &luma, &chroma, filter, None, false, 16);
    deblock_in_sections(&mut sec10, &luma, &chroma, filter, None, false, 3);
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        assert_eq!(
            whole10.plane(plane).unwrap().samples(),
            sec10.plane(plane).unwrap().samples()
        );
    }
}

#[test]
fn lossless_and_disabled_flags_preserve_samples_while_enabled_filters() {
    let before = make_ws::<u8>(32, 32, BitDepth::Eight, PixelFormat::Yuv420);
    let mut lossless_ws = make_ws::<u8>(32, 32, BitDepth::Eight, PixelFormat::Yuv420);
    let luma_ll = tile_blocks(8, 8, 2, 1, 160, true);
    let chroma_ll = tile_blocks(8, 8, 2, 1, 160, true);
    deblock_in_sections(
        &mut lossless_ws,
        &luma_ll,
        &chroma_ll,
        full_filter([true; 4], [0; 4]),
        None,
        false,
        8,
    );
    assert_eq!(
        lossless_ws.plane(PlaneId::Y).unwrap().samples(),
        before.plane(PlaneId::Y).unwrap().samples()
    );

    let mut active_ws = make_ws::<u8>(32, 32, BitDepth::Eight, PixelFormat::Yuv420);
    let luma = tile_blocks(8, 8, 2, 1, 160, false);
    let chroma = tile_blocks(8, 8, 2, 1, 160, false);
    deblock_in_sections(
        &mut active_ws,
        &luma,
        &chroma,
        full_filter([true; 4], [0; 4]),
        None,
        false,
        8,
    );
    assert_ne!(
        active_ws.plane(PlaneId::Y).unwrap().samples(),
        before.plane(PlaneId::Y).unwrap().samples()
    );
}

#[test]
fn tile_boundary_flag_and_strength_cache_behave_as_specified() {
    let mut seq = SequenceHeader::minimal_intra(128, 128).unwrap();
    (seq.general.seq_tier, seq.general.seq_level_idx) = (Tier::Main, LevelIdx::from_bits(0));
    seq.partition.as_mut().unwrap().use_128x128_superblock = false;
    let tq = seq.transform_quant_entropy.as_mut().unwrap();
    (tq.enable_avg_cdf, tq.avg_cdf_type) = (true, 1);
    let tile = seq.tile.as_mut().unwrap();
    (tile.seq_tile_info_present_flag, tile.allow_tile_info_change) = (true, Some(false));
    tile.params = Some(TileParams {
        tile_cols: 2,
        tile_rows: 2,
        tile_cols_log2: 1,
        tile_rows_log2: 1,
        sb_cols: 2,
        sb_rows: 2,
        uniform_spacing: true,
        covers_cols: true,
        covers_rows: true,
    });
    let mut reader = BitReader::new(&[0_u8], ByteOffset::new(0));
    let tile_info = parse_tile_info(
        &mut reader,
        &seq,
        FrameSize::new(128, 128),
        true,
        false,
        false,
    )
    .unwrap();
    let mut cross = make_ws::<u8>(128, 128, BitDepth::Eight, PixelFormat::Yuv420);
    let mut blocked = make_ws::<u8>(128, 128, BitDepth::Eight, PixelFormat::Yuv420);
    let luma = tile_blocks(32, 32, 2, 1, 180, false);
    let chroma = tile_blocks(32, 32, 2, 1, 180, false);
    let filter = full_filter([true; 4], [0; 4]);
    deblock_in_sections(
        &mut cross,
        &luma,
        &chroma,
        filter,
        Some(&tile_info),
        false,
        32,
    );
    deblock_in_sections(
        &mut blocked,
        &luma,
        &chroma,
        filter,
        Some(&tile_info),
        true,
        32,
    );
    assert_ne!(
        cross.plane(PlaneId::Y).unwrap().samples(),
        blocked.plane(PlaneId::Y).unwrap().samples()
    );

    let mut cache = StrengthCache::new(0, 0, BitDepth::Eight);
    let s0 = cache.get(120);
    assert_eq!(cache.get(120), s0);
    cache.prepare(12, 1, BitDepth::Eight);
    assert_ne!(cache.get(120), s0);
}
