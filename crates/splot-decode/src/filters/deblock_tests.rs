// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::grid::DeblockGridStorage;
use super::*;
use crate::filters::wienerns_lr::recon::{StripeCarry, StripeFringes};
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
    sub: (usize, usize),
    storage: &mut Vec<MiCell>,
) -> Result<MiGridStorage, DeblockError> {
    let mut grid = MiGridStorage::new_chroma(mi_cols, sub, storage);
    grid.reset(mi_rows)?;
    grid.fill((mi_rows, mi_cols), blocks, 0)?;
    Ok(grid)
}

fn plane_facts(
    luma: &[DeblockBlock],
    chroma: Option<&[DeblockBlock]>,
    extent: (usize, usize),
) -> PlaneFacts {
    let mut facts = PlaneFacts::default();
    match chroma {
        None => {
            facts.reset(extent, PlaneId::Y).unwrap();
            facts.paint_records(luma, extent, (0, 0));
        }
        Some(records) => {
            facts
                .reset((extent.0.div_ceil(2), extent.1.div_ceil(2)), PlaneId::U)
                .unwrap();
            facts.paint_records(records, extent, (1, 1));
        }
    }
    facts
}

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
    f: impl FnOnce(&mut PlaneCtx<'_, '_, T>) -> R,
) -> R {
    let (width, height) = coded_plane_dimensions(ws, plane).unwrap();
    let mut views = ws.planes_mut().unwrap();
    let view = views[plane.index()].as_mut().unwrap();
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

fn prepare_plan(
    luma: &[DeblockBlock],
    chroma: &[DeblockBlock],
    mi_rows: usize,
    mi_cols: usize,
    params: DeblockingFilterParams,
    tile_info: Option<&TileInfo>,
    disable_cross_tile: bool,
) -> Option<FrameDeblock> {
    FrameDeblock::prepare(
        luma,
        chroma,
        mi_rows,
        mi_cols,
        params,
        tile_info,
        disable_cross_tile,
        DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut DeblockGridStorage::default(),
    )
}

fn advance_plan<T: ReconSample>(
    plan: &mut FrameDeblock,
    source: &mut FrontierRows<T>,
    row_end: usize,
    bit_depth: BitDepth,
) {
    crate::test_support::with_auto_backend!(backend => {
        plan.advance_source(backend, source, row_end, bit_depth)
    })
    .unwrap();
}

fn deblock_live(
    ws: &mut CurrentFrameWorkspace<u8>,
    blocks: &[DeblockBlock],
    mi_rows: usize,
    mi_cols: usize,
    params: DeblockingFilterParams,
    tile_info: Option<&TileInfo>,
    disable_cross_tile: bool,
) {
    let Some(mut plan) = prepare_plan(
        blocks,
        blocks,
        mi_rows,
        mi_cols,
        params,
        tile_info,
        disable_cross_tile,
    ) else {
        return;
    };
    let mut source = source_from_workspace(ws);
    advance_plan(&mut plan, &mut source, mi_rows, BitDepth::Eight);
    copy_rows_to_workspace(&mut source, ws);
}

fn fill_rect(
    ws: &mut CurrentFrameWorkspace<u8>,
    plane: PlaneId,
    xs: core::ops::Range<usize>,
    ys: core::ops::Range<usize>,
    sample: u8,
) {
    for y in ys {
        for x in xs.clone() {
            ws.set_reconstructed_sample(plane, x, y, sample).unwrap();
        }
    }
}

fn run_deblock(
    ws: &mut CurrentFrameWorkspace<u8>,
    blocks: &[DeblockBlock],
    mi_rows: usize,
    mi_cols: usize,
    apply: [bool; 4],
) {
    let mut params = filter(apply);
    params.allow_df_sub_pu = blocks.iter().any(|b| b.sub_pu_size.is_some());
    deblock_live(ws, blocks, mi_rows, mi_cols, params, None, false);
}

fn patterned_workspace(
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
    let mut ws = CurrentFrameWorkspace::new(info, 0).unwrap();
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let (pw, ph) = coded_plane_dimensions(&ws, plane).unwrap();
        let shift = usize::from(plane != PlaneId::Y);
        for y in 0..ph {
            for x in 0..pw {
                let band = ((x / (32 >> shift)) + (y / (32 >> shift))) & 1;
                ws.set_reconstructed_sample(plane, x, y, 100 + 8 * band as u8)
                    .unwrap();
            }
        }
    }
    ws
}

fn assert_ws_eq(actual: &CurrentFrameWorkspace<u8>, expected: &CurrentFrameWorkspace<u8>) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        assert_eq!(
            actual.plane(plane).unwrap().samples(),
            expected.plane(plane).unwrap().samples()
        );
    }
}

fn assert_smoothed_step(p0: u8, q0: u8, reason: &str) {
    assert!(
        (100..=108).contains(&p0) && (100..=108).contains(&q0) && (p0 > 100 || q0 < 108),
        "{reason}: {p0}/{q0}"
    );
}

fn two_by_two_tile_info() -> TileInfo {
    use splot_core::bitio::BitReader;
    use splot_core::headers::frame::{FrameSize, parse_tile_info};
    use splot_core::headers::sequence::{LevelIdx, SequenceHeader, Tier};
    use splot_core::span::ByteOffset;
    use splot_core::tile::TileParams;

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
    parse_tile_info(
        &mut reader,
        &seq,
        FrameSize::new(128, 128),
        true,
        false,
        false,
    )
    .unwrap()
}

fn append_streamed_records(
    plan: &mut FrameDeblock,
    luma: Vec<DeblockBlock>,
    chroma: ChromaDeblockRecords,
) {
    let mut records = crate::filters::wienerns_lr::FrameFilterRecords {
        has_deblock_sub_pu: [
            luma.iter().any(|b| b.sub_pu_size.is_some()),
            chroma.iter().any(|b| b.sub_pu_size.is_some()),
        ],
        deblock_blocks: luma,
        chroma_deblock_blocks: chroma,
        ..Default::default()
    };
    plan.append_records(&mut records);
    assert_eq!(records.has_deblock_sub_pu, [false; 2]);
}

fn run_streamed_sb_rows(
    plan: &mut FrameDeblock,
    source: &mut FrontierRows<u8>,
    mi_rows: usize,
    luma: &[DeblockBlock],
    chroma: &[DeblockBlock],
    mut on_step: impl FnMut(usize, &FrameDeblock),
) {
    for sb_row in 0..(mi_rows / 16) {
        let start = sb_row * 16;
        let end = start + 16;
        let lp: Vec<_> = luma
            .iter()
            .copied()
            .filter(|b| (start..end).contains(&(b.r as usize)))
            .collect();
        let cp: Vec<_> = chroma
            .iter()
            .copied()
            .filter(|b| (start..end).contains(&(b.r as usize)))
            .collect();
        append_streamed_records(plan, lp, cp);
        advance_plan(
            plan,
            source,
            if end == mi_rows { mi_rows } else { end - 6 },
            BitDepth::Eight,
        );
        on_step(start, plan);
    }
}

#[test]
fn incremental_stripe_window_and_clipped_height_match_whole_frame() {
    let params = filter([true; 4]);

    let blocks_8x16 = deblock_blocks(8, 16);
    let make_step = || {
        let mut ws = yuv420_workspace(64, 32, 0);
        fill_rect(&mut ws, PlaneId::Y, 0..32, 0..32, 100);
        fill_rect(&mut ws, PlaneId::Y, 32..64, 0..32, 108);
        ws
    };
    let (mut combined, mut staged) = (make_step(), make_step());
    deblock_live(&mut combined, &blocks_8x16, 8, 16, params, None, false);
    let mut plan = prepare_plan(&blocks_8x16, &blocks_8x16, 8, 16, params, None, false).unwrap();
    let mut src = source_from_workspace(&mut staged);
    advance_plan(&mut plan, &mut src, 8, BitDepth::Eight);
    copy_rows_to_workspace(&mut src, &mut staged);
    assert_eq!(
        crate::test_support::frame_digest(&staged.freeze().unwrap()),
        crate::test_support::frame_digest(&combined.freeze().unwrap()),
    );

    let blocks = deblock_blocks(32, 32);
    let mut expected = patterned_workspace(128, 128, 128);
    deblock_live(&mut expected, &blocks, 32, 32, params, None, false);

    let mut actual = patterned_workspace(128, 128, 128);
    let mut plan = prepare_plan(&blocks, &blocks, 32, 32, params, None, false).unwrap();
    assert_eq!(plan.final_luma_rows(1), 0);
    let mut source = source_from_workspace(&mut actual);
    let mut win_plan = prepare_plan(&blocks, &blocks, 32, 32, params, None, false).unwrap();
    let mut win_source = source_from_workspace(&mut patterned_workspace(128, 128, 128));
    for end in [16, 32] {
        advance_plan(&mut plan, &mut source, end, BitDepth::Eight);
    }
    assert_eq!(plan.final_luma_rows(1), 128);
    copy_rows_to_workspace(&mut source, &mut actual);
    assert_ws_eq(&actual, &expected);

    advance_plan(&mut win_plan, &mut win_source, 16, BitDepth::Eight);
    assert_eq!(
        (win_plan.final_luma_rows(0), win_plan.final_luma_rows(1)),
        (56, 48)
    );
    let mut fringes = StripeFringes::default();
    assert!(
        fringes
            .capture(
                &mut win_source,
                &mut StripeCarry::default(),
                (0, 33),
                8,
                [true; 3],
                [false; 3],
            )
            .is_err()
    );
    let mut carry = StripeCarry::default();
    fringes
        .capture(
            &mut win_source,
            &mut carry,
            (0, 32),
            8,
            [true; 3],
            [false; 3],
        )
        .unwrap();
    for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let exp_p = expected.plane(id).unwrap();
        let (w, s) = (exp_p.storage_size().width(), exp_p.stride_samples());
        let (p_end, win_end) = if id == PlaneId::Y { (32, 40) } else { (16, 24) };
        for y in p_end..win_end {
            assert_eq!(
                fringes.row(id, y).unwrap(),
                &exp_p.samples()[y * s..y * s + w]
            );
        }
    }
    advance_plan(&mut win_plan, &mut win_source, 32, BitDepth::Eight);
    let mut later = StripeFringes::default();
    later
        .capture(
            &mut win_source,
            &mut carry,
            (32, 128),
            8,
            [true; 3],
            [false; 3],
        )
        .unwrap();
    for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let exp_p = expected.plane(id).unwrap();
        let (w, s) = (exp_p.storage_size().width(), exp_p.stride_samples());
        let (win_start, p_start) = if id == PlaneId::Y { (24, 32) } else { (8, 16) };
        for y in win_start..p_start {
            assert_eq!(
                later.row(id, y).unwrap(),
                &exp_p.samples()[y * s..y * s + w]
            );
        }
    }

    let blocks_clip = deblock_blocks(18, 16);
    let mut exp_clip = patterned_workspace(64, 72, 70);
    let mut act_clip = patterned_workspace(64, 72, 70);
    deblock_live(&mut exp_clip, &blocks_clip, 18, 16, params, None, false);
    let mut p_clip = prepare_plan(&blocks_clip, &blocks_clip, 18, 16, params, None, false).unwrap();
    let mut s_clip = source_from_workspace(&mut act_clip);
    advance_plan(&mut p_clip, &mut s_clip, 18, BitDepth::Eight);
    assert_eq!(p_clip.final_luma_rows(1), 72);
    copy_rows_to_workspace(&mut s_clip, &mut act_clip);
    assert_ws_eq(&act_clip, &exp_clip);
    let mut cf = StripeFringes::default();
    cf.capture(
        &mut s_clip,
        &mut StripeCarry::default(),
        (0, 70),
        16,
        [true; 3],
        [false; 3],
    )
    .unwrap();
    assert!(cf.row(PlaneId::Y, 71).is_some());
    assert!(cf.row(PlaneId::Y, 72).is_none());
}

#[test]
fn appended_owned_and_tile_boundary_deblock_plans_match_whole_frame() {
    let (mi_rows, mi_cols, params) = (32, 32, filter([true; 4]));
    let blocks = deblock_blocks(mi_rows, mi_cols);
    let mut chroma = ChromaDeblockRecords::default();
    let mut parts = [
        ChromaDeblockRecords::default(),
        ChromaDeblockRecords::default(),
    ];
    for (i, b) in blocks.iter().enumerate() {
        let cb = DeblockBlock {
            qindex: 60 + 20 * (i % 4) as u16,
            ..*b
        };
        chroma.push(cb);
        parts[usize::from(cb.r >= 16)].push(cb);
    }
    let mut exp = patterned_workspace(128, 128, 128);
    let mut s_exp = source_from_workspace(&mut exp);
    advance_plan(
        &mut prepare_plan(&blocks, &chroma, mi_rows, mi_cols, params, None, false).unwrap(),
        &mut s_exp,
        mi_rows,
        BitDepth::Eight,
    );
    copy_rows_to_workspace(&mut s_exp, &mut exp);

    let mut act = patterned_workspace(128, 128, 128);
    let mut s_act = source_from_workspace(&mut act);
    let mut plan = prepare_plan(&[], &[], mi_rows, mi_cols, params, None, false).unwrap();
    let split = blocks.iter().position(|b| b.r >= 16).unwrap();
    for ((lp, cp), adv) in [blocks[..split].to_vec(), blocks[split..].to_vec()]
        .into_iter()
        .zip(parts)
        .zip([10, 32])
    {
        append_streamed_records(&mut plan, lp, cp);
        advance_plan(&mut plan, &mut s_act, adv, BitDepth::Eight);
    }
    copy_rows_to_workspace(&mut s_act, &mut act);
    assert_ws_eq(&act, &exp);

    let fixture = include_bytes!(
        "../../../../tests/conformance/vectors/valid/\
         syn-2frame-multirow-inter-64x256-10bit-q100.ivf"
    );
    let (_, core) = crate::prediction::inter::test_support::fixture_sequence_and_key_core(fixture);
    let owned_blocks = blocks.clone();
    let (owned_ptr, owned_cap) = (owned_blocks.as_ptr(), owned_blocks.capacity());
    let mut borrowed_ws = patterned_workspace(128, 128, 128);
    let mut owned_ws = patterned_workspace(128, 128, 128);
    let mut b_plan = prepare_plan(&blocks, &blocks, mi_rows, mi_cols, params, None, false).unwrap();
    let mut o_plan = FrameDeblock::prepare_owned(
        OwnedDeblockRecords {
            grids: DeblockGridStorage::default(),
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
    let (mut bs, mut os) = (
        source_from_workspace(&mut borrowed_ws),
        source_from_workspace(&mut owned_ws),
    );
    for end in [16, 32] {
        advance_plan(&mut b_plan, &mut bs, end, BitDepth::Eight);
        advance_plan(&mut o_plan, &mut os, end, BitDepth::Eight);
    }
    copy_rows_to_workspace(&mut bs, &mut borrowed_ws);
    copy_rows_to_workspace(&mut os, &mut owned_ws);
    assert_ws_eq(&owned_ws, &borrowed_ws);
    let mut records = o_plan.finish();
    assert_eq!(
        (
            records.blocks.len(),
            records.blocks.as_ptr(),
            records.blocks.capacity(),
            records.chroma.len()
        ),
        (blocks.len(), owned_ptr, owned_cap, blocks.len())
    );
    let addrs = |g: &DeblockGridStorage| {
        (
            g.cells.as_ptr(),
            g.chroma.as_ptr(),
            g.facts
                .each_ref()
                .map(|f| (f.keys.as_ptr(), f.info.as_ptr(), f.qindex.as_ptr())),
        )
    };
    let orig = addrs(&records.grids);
    for i in 0..8 {
        let active = if i % 2 == 0 {
            [true, true, false, false]
        } else {
            [true; 4]
        };
        records = FrameDeblock::prepare_owned(
            records,
            mi_rows,
            mi_cols,
            filter(active),
            core.tile_info.clone(),
            false,
            DeblockQuantDeltas::ZERO,
            (1, 1),
        )
        .unwrap()
        .finish();
        assert_eq!(addrs(&records.grids), orig);
    }

    let tile_info = two_by_two_tile_info();
    assert_eq!(tile_info.mi_col_starts.as_ref(), &[0, 16, 32]);
    assert_eq!(tile_info.mi_row_starts.as_ref(), &[0, 16, 32]);
    for disable_cross in [false, true] {
        let make = || {
            let mut ws = yuv420_workspace(128, 128, 100);
            fill_rect(&mut ws, PlaneId::Y, 64..128, 0..128, 108);
            ws
        };
        let (mut exp_t, mut act_t) = (make(), make());
        deblock_live(
            &mut exp_t,
            &blocks,
            mi_rows,
            mi_cols,
            params,
            Some(&tile_info),
            disable_cross,
        );
        let mut tp = prepare_plan(
            &blocks,
            &blocks,
            mi_rows,
            mi_cols,
            params,
            Some(&tile_info),
            disable_cross,
        )
        .unwrap();
        let mut ts = source_from_workspace(&mut act_t);
        advance_plan(&mut tp, &mut ts, mi_rows, BitDepth::Eight);
        copy_rows_to_workspace(&mut ts, &mut act_t);
        assert_ws_eq(&act_t, &exp_t);
        let (p0, q0) = (
            act_t.reconstructed_sample(PlaneId::Y, 63, 16).unwrap(),
            act_t.reconstructed_sample(PlaneId::Y, 64, 16).unwrap(),
        );
        if disable_cross {
            assert_eq!((p0, q0), (100, 108));
        } else {
            assert_smoothed_step(p0, q0, "cross-tile edge must filter");
        }
    }
}

#[test]
fn tip_and_sub_pu_geometry_and_cross_tile_rules() {
    for ((unit, chroma, sb), expected) in [
        ((8, false, false), (3, 3)),
        ((16, false, true), (6, 6)),
        ((4, true, true), (1, 1)),
        ((8, true, true), (2, 3)),
        ((8, true, false), (3, 3)),
        ((32, false, false), (8, 8)),
        ((32, true, true), (2, 4)),
    ] {
        assert_eq!(deblock_filter_max_width(unit, chroma, sb), expected);
    }
    for (size, max, chroma, expected) in [
        (64, 8, true, (8, true)),
        (8, 8, false, (4, true)),
        (16, 16, false, (8, true)),
        (4, 8, false, (4, false)),
    ] {
        assert_eq!(sub_pu_filter_dimension(size, max, chroma), expected);
    }
    let mut b = deblock_blocks(1, 1);
    b[0].sub_pu_size = Some(DeblockSubPuSize::square(8));
    assert_eq!(
        (
            sub_pu_dimension(&b[0], 0, 1, 1),
            sub_pu_dimension(&b[0], 1, 1, 1)
        ),
        (4, 4)
    );
    b[0].sub_pu_size = Some(DeblockSubPuSize::new(16, 8));
    assert_eq!(
        (
            sub_pu_dimension(&b[0], 0, 1, 1),
            sub_pu_dimension(&b[0], 1, 1, 1)
        ),
        (8, 4)
    );

    let (col_starts, row_starts) = ([0, 16, 32], [0, 8, 16]);
    assert!(tip_tile_edge(Some(&col_starts), 64, 0) && tip_tile_edge(Some(&col_starts), 32, 1));
    assert!(tip_tile_edge(Some(&row_starts), 32, 0) && tip_tile_edge(Some(&row_starts), 16, 1));
    assert!(!tip_tile_edge(Some(&col_starts), 16, 0) && !tip_tile_edge(None, 64, 0));

    let mut ws = yuv420_workspace(32, 32, 0);
    fill_rect(&mut ws, PlaneId::Y, 0..16, 0..32, 100);
    fill_rect(&mut ws, PlaneId::Y, 16..32, 0..32, 108);
    crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
        backend, &mut ws, 16, QuantizationParams::inferred_tip(100, 0, 0), 0, None, false, BitDepth::Eight
    ))
    .unwrap();
    assert_smoothed_step(
        ws.reconstructed_sample(PlaneId::Y, 15, 8).unwrap(),
        ws.reconstructed_sample(PlaneId::Y, 16, 8).unwrap(),
        "TIP PU edge",
    );

    for disable_cross in [true, false] {
        let mut tws = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
            128,
            64,
            BitDepth::Eight,
            PixelFormat::Yuv420,
        )
        .unwrap();
        fill_rect(&mut tws, PlaneId::Y, 0..64, 0..64, 100);
        fill_rect(&mut tws, PlaneId::Y, 64..128, 0..64, 108);
        crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
            backend, &mut tws, 16, QuantizationParams::inferred_tip(100, 0, 0), 0, Some((&col_starts, &row_starts)), disable_cross, BitDepth::Eight
        ))
        .unwrap();
        let (p0, q0) = (
            tws.reconstructed_sample(PlaneId::Y, 63, 8).unwrap(),
            tws.reconstructed_sample(PlaneId::Y, 64, 8).unwrap(),
        );
        if disable_cross {
            assert_eq!((p0, q0), (100, 108));
        } else {
            assert_smoothed_step(p0, q0, "TIP tile edge");
        }
    }

    for (fmt, cw, bound) in [(PixelFormat::Yuv422, 16, 8), (PixelFormat::Yuv444, 32, 16)] {
        let mut cws = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
            32,
            32,
            BitDepth::Eight,
            fmt,
        )
        .unwrap();
        fill_rect(&mut cws, PlaneId::U, 0..bound, 0..32, 100);
        fill_rect(&mut cws, PlaneId::U, bound..cw, 0..32, 108);
        crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
            backend, &mut cws, 16, QuantizationParams::inferred_tip(100, 0, 0), 0, None, false, BitDepth::Eight
        ))
        .unwrap();
        assert_smoothed_step(
            cws.reconstructed_sample(PlaneId::U, bound - 1, 8).unwrap(),
            cws.reconstructed_sample(PlaneId::U, bound, 8).unwrap(),
            "TIP chroma",
        );
    }
}

#[expect(clippy::too_many_arguments)]
fn blk(
    r: usize,
    c: usize,
    n4w: u8,
    n4h: u8,
    tx: u8,
    pu: (usize, usize),
    sub_pu: Option<DeblockSubPuSize>,
    skip: bool,
    qindex: u16,
) -> DeblockBlock {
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
}

#[expect(clippy::many_single_char_names)]
fn with_plane_band<R>(
    ws: &mut CurrentFrameWorkspace<u8>,
    plane: PlaneId,
    f: impl FnOnce(&mut PlaneBand<'_, u8>) -> R,
) -> R {
    let (w, h) = coded_plane_dimensions(ws, plane).unwrap();
    let mut views = ws.planes_mut().unwrap();
    let v = views[plane.index()].as_mut().unwrap();
    let s = v.stride_samples();
    f(&mut PlaneBand::plane(v.samples_mut(), s, w, h))
}

fn walk_test_workspace(width: usize, height: usize) -> CurrentFrameWorkspace<u8> {
    let mut ws = yuv420_workspace(width, height, 0);
    for plane in [PlaneId::Y, PlaneId::U] {
        let (pw, ph) = coded_plane_dimensions(&ws, plane).unwrap();
        for y in 0..ph {
            for x in 0..pw {
                let step = 10 * (((x >> 4) ^ (y >> 3)) & 1);
                let noise = if x < pw / 2 && y >= ph / 2 {
                    (x * 7 + y * 5) % 5
                } else {
                    0
                };
                let val = 80 + ((x + 2 * y) >> 2) % 64 + step + noise;
                ws.set_reconstructed_sample(plane, x, y, val as u8).unwrap();
            }
        }
    }
    ws
}

fn filter_edge_alone<const PLANE: usize, const PASS: usize>(
    ctx: &mut PlaneCtx<'_, '_, u8>,
    grid: &MiGrid<'_>,
    plane_pass: PlanePass,
    row: usize,
    col: usize,
) {
    if (PASS == 0 && col == 0) || (PASS == 1 && row == 0) {
        return;
    }
    let geom = PassGeometry {
        mi_rows: usize::MAX,
        mi_cols: usize::MAX,
        tile_starts: None,
        disable_loopfilters_across_tiles: false,
        width: ctx.width,
        height: ctx.height,
    };
    let strengths = StrengthCache::new(0, 0, BitDepth::Eight);
    let edge = edges::edge_at::<PLANE, PASS>(
        grid,
        plane_pass.edge_context(row, col, false),
        &geom,
        &strengths,
    )
    .unwrap();
    if !edge.is_none() {
        let (xp, yp) = (
            (col * MI_SIZE) >> plane_pass.plane_sub_x,
            (row * MI_SIZE) >> plane_pass.plane_sub_y,
        );
        filter_edge_lines::<u8, PASS>((xp, yp, edge), ctx, BitDepth::Eight).unwrap();
    }
}

fn assert_walk_matches_every_edge(
    grid: &MiGrid<'_>,
    plane: usize,
    (w, h): (usize, usize),
    (mi_rows, mi_cols): (usize, usize),
) {
    let plane_id = plane_index_to_id(plane);
    for allow_df_sub_pu in [false, true] {
        let mut f = filter([true; 4]);
        f.allow_df_sub_pu = allow_df_sub_pu;
        let pass = |p| {
            PlanePass::active(
                plane,
                p,
                f,
                DeblockQuantDeltas::ZERO,
                BitDepth::Eight,
                PixelFormat::Yuv420,
                &(0..mi_rows),
            )
            .unwrap()
        };
        let mut walked = walk_test_workspace(w, h);
        with_plane_band(&mut walked, plane_id, |band| {
            let mut edges = PassEdges::default();
            for pp in [pass(0), pass(1)] {
                let geom = PassGeometry {
                    mi_rows,
                    mi_cols,
                    tile_starts: None,
                    disable_loopfilters_across_tiles: false,
                    width: band.width,
                    height: band.height,
                };
                crate::test_support::with_auto_backend!(backend => {
                    edges.build(backend, grid, &pp, &geom).unwrap();
                    let mut ctx = PlaneCtx::new(band).unwrap();
                    if pp.pass == 0 {
                        edges.apply::<u8, 0>(backend, &mut ctx, BitDepth::Eight).unwrap();
                    } else {
                        edges.apply::<u8, 1>(backend, &mut ctx, BitDepth::Eight).unwrap();
                    }
                });
            }
        });
        let mut reference = walk_test_workspace(w, h);
        with_plane_ctx(&mut reference, plane_id, |ctx| {
            for pp in [pass(0), pass(1)] {
                let edge_fn = match (plane, pp.pass) {
                    (0, 0) => filter_edge_alone::<0, 0>,
                    (0, _) => filter_edge_alone::<0, 1>,
                    (_, 0) => filter_edge_alone::<1, 0>,
                    _ => filter_edge_alone::<1, 1>,
                };
                for row in (0..mi_rows).step_by(1 << pp.plane_sub_y) {
                    for col in (0..mi_cols).step_by(1 << pp.plane_sub_x) {
                        edge_fn(ctx, grid, pp, row, col);
                    }
                }
            }
        });
        let orig = walk_test_workspace(w, h);
        let got = walked.plane(plane_id).unwrap().samples();
        let exp = reference.plane(plane_id).unwrap().samples();
        assert_eq!(got, exp, "plane {plane} sub-PU {allow_df_sub_pu}");
        assert!(
            exp.iter()
                .zip(orig.plane(plane_id).unwrap().samples())
                .filter(|(a, b)| a != b)
                .count()
                > 64
        );
    }
}

#[test]
fn batched_passes_match_every_edge_alone_luma_and_chroma() {
    let sq = Some(DeblockSubPuSize::square(8));
    let wide = Some(DeblockSubPuSize::new(16, 8));
    let b1 = [
        blk(0, 0, 4, 8, 9, (0, 0), None, false, 100),
        blk(0, 4, 4, 4, 2, (0, 4), sq, false, 180),
        blk(4, 4, 4, 4, 2, (0, 4), sq, false, 180),
        blk(0, 8, 8, 4, 10, (0, 8), None, false, 160),
        blk(4, 8, 4, 4, 2, (4, 8), None, true, 140),
        blk(4, 12, 4, 4, 2, (4, 8), None, true, 140),
        blk(8, 0, 8, 8, 3, (8, 0), wide, false, 90),
        blk(8, 8, 8, 8, 3, (8, 0), wide, false, 90),
    ];
    let s1 = build_mi_grid(&b1, 16, 16, &mut DeblockGridStorage::default()).unwrap();
    let f1 = plane_facts(&b1, None, (16, 16));
    assert_walk_matches_every_edge(
        &MiGrid {
            facts: Some(&f1),
            ..MiGrid::new(&s1, None, &b1, &[])
        },
        0,
        (64, 64),
        (16, 16),
    );

    let tall = Some(DeblockSubPuSize::new(64, 8));
    let b2 = [
        blk(0, 0, 24, 8, 2, (0, 0), None, false, 100),
        blk(0, 24, 8, 4, 1, (0, 24), None, true, 160),
        DeblockBlock {
            lossless: true,
            ..blk(4, 24, 8, 4, 1, (4, 24), None, false, 70)
        },
        blk(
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
        blk(0, 40, 1, 8, 0, (0, 40), None, false, 120),
        blk(0, 41, 3, 8, 0, (0, 41), None, false, 200),
        blk(8, 0, 8, 12, 1, (8, 0), tall, false, 90),
        blk(8, 8, 8, 12, 1, (8, 0), None, true, 90),
        blk(8, 16, 12, 4, 2, (8, 16), None, false, 140),
        blk(12, 16, 12, 6, 1, (12, 16), None, false, 60),
        blk(18, 16, 3, 1, 1, (18, 16), None, false, 60),
        DeblockBlock {
            lossless: true,
            ..blk(18, 19, 9, 1, 1, (18, 19), None, false, 60)
        },
        blk(19, 16, 12, 1, 1, (19, 16), None, false, 60),
        blk(8, 28, 16, 12, 3, (8, 28), None, true, 180),
        blk(20, 0, 15, 1, 3, (20, 0), None, false, 220),
        DeblockBlock {
            lossless: true,
            ..blk(21, 0, 15, 7, 2, (21, 0), None, false, 40)
        },
        blk(20, 15, 8, 8, 3, (20, 15), None, false, 220),
        DeblockBlock {
            lossless: true,
            ..blk(20, 23, 21, 8, 3, (20, 23), None, false, 150)
        },
    ];
    let (mr, mc) = (28, 44);
    let s2 = build_mi_grid(&b2, mr, mc, &mut DeblockGridStorage::default()).unwrap();
    let frame = (4 * mc - 2, 4 * mr - 2);
    let fl = plane_facts(&b2, None, (mr, mc));
    assert_walk_matches_every_edge(
        &MiGrid {
            facts: Some(&fl),
            ..MiGrid::new(&s2, None, &b2, &[])
        },
        0,
        frame,
        (mr, mc),
    );

    let mut ch = b2.to_vec();
    ch.push(blk(0, 40, 4, 8, 1, (0, 40), None, false, 60));
    ch.push(blk(8, 16, 12, 12, 2, (8, 16), None, false, 60));
    let ov = overlay_mi_grid(
        &ch,
        (mr, mc),
        (1, 1),
        &mut DeblockGridStorage::default().chroma,
    )
    .unwrap();
    let fc = plane_facts(&b2, Some(&ch), (mr, mc));
    assert_walk_matches_every_edge(
        &MiGrid {
            facts: Some(&fc),
            ..MiGrid::new(&s2, Some(&ov), &b2, &ch)
        },
        1,
        frame,
        (mr, mc),
    );
}

fn assert_gather_and_apply<T: ReconSample + core::fmt::Debug + Eq>(
    mut direct: CurrentFrameWorkspace<T>,
    mut reference: CurrentFrameWorkspace<T>,
    bit_depth: BitDepth,
) {
    let plane = PlaneId::Y;
    let (width, height) = coded_plane_dimensions(&direct, plane).unwrap();
    let max_sample = bit_depth.max_sample();
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for y in 0..height {
        for x in 0..width {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let v = T::try_from_u16(((state >> 33) as u16) % (max_sample + 1)).unwrap();
            direct.set_reconstructed_sample(plane, x, y, v).unwrap();
            reference.set_reconstructed_sample(plane, x, y, v).unwrap();
        }
    }
    let ref_gather = |ws: &CurrentFrameWorkspace<T>, perp: PerpLine| -> Vec<T> {
        let (mx, my) = (
            width.saturating_sub(1) as isize,
            height.saturating_sub(1) as isize,
        );
        (0..2 * GATHER_HALF)
            .map(|i| {
                let off = i as isize - GATHER_HALF as isize;
                ws.reconstructed_sample(
                    plane,
                    (perp.x as isize + off * perp.dx as isize).clamp(0, mx) as usize,
                    (perp.y as isize + off * perp.dy as isize).clamp(0, my) as usize,
                )
                .unwrap()
            })
            .collect()
    };
    let ref_apply = |ws: &mut CurrentFrameWorkspace<T>, perp: PerpLine, p: DeblockSampleFilter| {
        let before = ref_gather(ws, perp);
        let mut line = before.clone();
        deblock_sample_filter(&mut line, &p).unwrap();
        for (i, (&new, &old)) in line.iter().zip(&before).enumerate() {
            if new.to_u16() != old.to_u16() {
                let (fx, fy) = perp.offset(i as isize - p.boundary as isize).unwrap();
                ws.set_reconstructed_sample(plane, fx, fy, new).unwrap();
            }
        }
    };
    for &(x, y) in &[
        (GATHER_HALF, GATHER_HALF),
        (4, 0),
        (width - 4, height - 1),
        (width / 2, height / 2),
        (0, height - 4),
        (width - 1, 4),
    ] {
        for (dx, dy) in [(1, 0), (0, 1)] {
            let perp = PerpLine::new(x, y, dx, dy);
            assert_eq!(
                with_plane_ctx(&mut direct, plane, |ctx| gather_line(ctx, perp)).to_vec(),
                ref_gather(&reference, perp)
            );
        }
    }
    let base = DeblockSampleFilter {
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
        (GATHER_HALF, 2, 1, 0),
        (width / 2, height / 2, 1, 0),
        (width / 2, height / 2, 0, 1),
        (width - GATHER_HALF, height - 3, 1, 0),
        (4, GATHER_HALF, 0, 1),
    ] {
        let perp = PerpLine::new(x, y, dx, dy);
        with_plane_ctx(&mut direct, plane, |ctx| {
            apply_sample_filter(ctx, perp, base).unwrap();
        });
        ref_apply(&mut reference, perp, base);
    }
    for p in [
        base,
        DeblockSampleFilter {
            max_width_neg: 2,
            prev_lossless: true,
            ..base
        },
        DeblockSampleFilter {
            max_width_pos: 2,
            curr_lossless: true,
            ..base
        },
        DeblockSampleFilter {
            prev_lossless: true,
            curr_lossless: true,
            ..base
        },
    ] {
        for &(x, y, dx, dy, lanes) in &[
            (16, 4, 1, 0, MI_SIZE),
            (4, 11, 0, 1, MI_SIZE),
            (16, 12, 1, 0, 2),
            (20, 11, 0, 1, 3),
        ] {
            let perp = PerpLine::new(x, y, dx, dy);
            with_plane_ctx(&mut direct, plane, |ctx| {
                apply_edge_samples(ctx, perp, lanes, p).unwrap();
            });
            for lane in 0..lanes {
                ref_apply(
                    &mut reference,
                    PerpLine::new(x + dy * lane, y + dx * lane, dx, dy),
                    p,
                );
            }
        }
    }
    assert_eq!(
        direct.samples(plane).unwrap(),
        reference.samples(plane).unwrap()
    );
}

#[test]
fn gather_apply_strength_cache_and_edge_unit_invariants() {
    assert_gather_and_apply(
        yuv420_workspace(34, 22, 0),
        yuv420_workspace(34, 22, 0),
        BitDepth::Eight,
    );
    assert_gather_and_apply(
        yuv420_workspace_with(BitDepth::Ten, 34, 22, 0u16),
        yuv420_workspace_with(BitDepth::Ten, 34, 22, 0u16),
        BitDepth::Ten,
    );

    for bd in [BitDepth::Eight, BitDepth::Ten] {
        for (qd, df) in [(0, 0), (-6, 3), (12, -2)] {
            let cache = StrengthCache::new(qd, df, bd);
            for q in (0u32..=300).chain([301, 304, 1000, u32::MAX]) {
                let d = adaptive_strength(deblock_level(q, qd, df, bd), bd);
                assert_eq!((cache.get(q), cache.get(q)), (d, d));
            }
        }
    }
    for q in [0u32, 1, 100, 255] {
        assert_eq!(q_clamped(q, 0, BitDepth::Eight), q);
    }
    let (qt, side) = adaptive_strength(100, BitDepth::Eight);
    assert!(qt > 0 && side == 1);
    assert_eq!(combine_strengths(3, 5, 2, 4), (4, 3));
    assert_eq!(combine_strengths(0, 5, 0, 4), (5, 4));
    assert_eq!(combine_strengths(3, 0, 2, 0), (3, 2));

    let p422 = PlanePass::active(
        1,
        0,
        filter([false, false, true, false]),
        DeblockQuantDeltas::ZERO,
        BitDepth::Eight,
        PixelFormat::Yuv422,
        &(0..1),
    )
    .unwrap();
    assert_eq!(
        (p422.plane_sub_x, p422.plane_sub_y, p422.row_step),
        (1, 0, 1)
    );

    let mut noop = yuv420_workspace(64, 64, 100);
    deblock_live(&mut noop, &[], 16, 16, filter([false; 4]), None, false);
    assert!(noop.samples(PlaneId::Y).unwrap().iter().all(|&s| s == 100));

    let mut border_ws = yuv420_workspace(16, 16, 100);
    with_plane_ctx(&mut border_ws, PlaneId::Y, |ctx| {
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

    for perp in [PerpLine::new(8, 12, 1, 0), PerpLine::new(16, 8, 0, 1)] {
        let run = |w, h| {
            let mut ws = yuv420_workspace(w, h, 100);
            for y in 0..h {
                for x in 0..w {
                    if (perp.dx == 1 && x >= perp.x) || (perp.dy == 1 && y >= perp.y) {
                        ws.set_reconstructed_sample(PlaneId::Y, x, y, 108).unwrap();
                    }
                }
            }
            with_plane_ctx(&mut ws, PlaneId::Y, |ctx| {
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
            ws
        };
        let (complete, partial) = (run(20, 16), run(18, 14));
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
                    complete.reconstructed_sample(PlaneId::Y, x, y)
                );
            }
        }
    }
    let p_ws = yuv420_workspace(18, 14, 100);
    assert_eq!(coded_plane_dimensions(&p_ws, PlaneId::Y), Some((18, 14)));
    assert_eq!(coded_plane_dimensions(&p_ws, PlaneId::U), Some((9, 7)));
    assert_eq!(coded_plane_dimensions(&p_ws, PlaneId::V), Some((9, 7)));
}

#[test]
fn grid_overlays_edge_gating_and_pass_direction_filters() {
    let b0 = [DeblockBlock {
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
    let st = build_mi_grid(&b0, 16, 16, &mut DeblockGridStorage::default()).unwrap();
    let g = MiGrid::new(&st, None, &b0, &[]);
    assert!(
        g.cell::<0>(0, 0)
            .is_some_and(|i| i.lossless && i.tx == 3 && (i.r, i.c) == (0, 0))
    );
    assert!(g.cell::<0>(7, 7).is_some() && g.cell::<0>(8, 8).is_none());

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
    let ord = DeblockBlock {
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
    let ov = overlay_mi_grid(
        &[ord],
        (8, 8),
        (1, 1),
        &mut DeblockGridStorage::default().chroma,
    )
    .unwrap();
    let ord_s = [ord];
    let ov_grid = MiGrid::new(&base, Some(&ov), &luma, &ord_s);
    let info = ov_grid.cell::<1>(1, 3).unwrap();
    assert_eq!(
        (
            info.prediction.base_r,
            info.prediction.base_c,
            info.r,
            info.c,
            info.tx,
            info.qindex,
            info.skip,
            info.lossless
        ),
        (7, 7, 0, 2, 5, 255, false, true)
    );
    assert_eq!(info.sub_pu_size, Some(DeblockSubPuSize::new(4, 8)));

    let c_rec = crate::filters::wienerns_lr::chroma_transform_deblock_block(
        8,
        12,
        3,
        None,
        (1, 1),
        77,
        false,
    )
    .unwrap();
    assert_eq!(
        (
            c_rec.r,
            c_rec.c,
            c_rec.prediction.base_r,
            c_rec.prediction.base_c
        ),
        (6, 4, 6, 4)
    );
    let l16 = deblock_blocks(16, 16);
    let b16 = build_mi_grid(&l16, 16, 16, &mut DeblockGridStorage::default()).unwrap();
    let o16 = overlay_mi_grid(
        &[c_rec],
        (16, 16),
        (1, 1),
        &mut DeblockGridStorage::default().chroma,
    )
    .unwrap();
    assert_eq!(
        MiGrid::new(&b16, Some(&o16), &l16, &[c_rec])
            .cell::<1>(6, 4)
            .unwrap()
            .qindex,
        77
    );

    let edge_run = |curr_skip: bool,
                    pred_bound: bool,
                    tile_edge: bool,
                    disable_cross: bool,
                    allow_sub_pu: bool| {
        let q = if pred_bound { 215 } else { 100 };
        let blocks = [
            DeblockBlock {
                r: 0,
                c: if pred_bound { 0 } else { 2 },
                prediction: prediction(0, 2, 3),
                n4w: 1,
                n4h: 1,
                tx: 3,
                sub_pu_size: None,
                qindex: q,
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
                qindex: q,
                skip: curr_skip,
                lossless: false,
            },
        ];
        let mut cells = vec![MiCell::default(); 64];
        (cells[4].base, cells[5].base) = (1, 2);
        let st = MiGridStorage::from_cells(16, cells);
        let grid = MiGrid::new(&st, None, &blocks, &[]);
        let mut ws = yuv420_workspace(64, 16, 100);
        fill_rect(&mut ws, PlaneId::Y, 20..64, 0..16, 108);
        with_plane_ctx(&mut ws, PlaneId::Y, |ctx| {
            deblock_filter_edge(
                ctx,
                &grid,
                EdgeContext {
                    row: 0,
                    col: 5,
                    plane_sub_x: 0,
                    plane_sub_y: 0,
                    allow_df_sub_pu: allow_sub_pu,
                    tile_edge,
                },
                disable_cross,
                &StrengthCache::new(0, 0, BitDepth::Eight),
            )
            .unwrap();
        });
        (
            ws.reconstructed_sample(PlaneId::Y, 19, 0).unwrap(),
            ws.reconstructed_sample(PlaneId::Y, 20, 0).unwrap(),
        )
    };
    assert_eq!(edge_run(true, false, false, false, false), (100, 108));
    let (p, q) = edge_run(false, false, false, false, false);
    assert_smoothed_step(p, q, "coded internal edge");
    assert_eq!(edge_run(false, false, true, true, false), (100, 108));
    let (p, q) = edge_run(false, false, true, false, false);
    assert_smoothed_step(p, q, "tile edge enabled");
    assert_eq!(edge_run(true, true, false, false, false), (100, 108));
    let (p, q) = edge_run(true, true, false, false, true);
    assert_smoothed_step(p, q, "sub-PU enabled");

    let mut ws_sub = yuv420_workspace(32, 8, 100);
    fill_rect(&mut ws_sub, PlaneId::Y, 8..32, 0..8, 108);
    run_deblock(
        &mut ws_sub,
        &[DeblockBlock {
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
        }],
        2,
        8,
        [true, false, false, false],
    );
    assert_smoothed_step(
        ws_sub.reconstructed_sample(PlaneId::Y, 7, 0).unwrap(),
        ws_sub.reconstructed_sample(PlaneId::Y, 8, 0).unwrap(),
        "internal PU",
    );

    let mut ws_cap = yuv420_workspace(128, 8, 100);
    fill_rect(&mut ws_cap, PlaneId::Y, 64..128, 0..8, 108);
    let pu_blk = |c| DeblockBlock {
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
        &mut ws_cap,
        &[pu_blk(0), pu_blk(16)],
        2,
        32,
        [true, false, false, false],
    );
    assert_eq!(
        (
            ws_cap.reconstructed_sample(PlaneId::Y, 60, 0),
            ws_cap.reconstructed_sample(PlaneId::Y, 67, 0)
        ),
        (Ok(100), Ok(108))
    );
    assert_smoothed_step(
        ws_cap.reconstructed_sample(PlaneId::Y, 63, 0).unwrap(),
        ws_cap.reconstructed_sample(PlaneId::Y, 64, 0).unwrap(),
        "PU cap",
    );

    let mut wv = yuv420_workspace(128, 64, 100);
    fill_rect(&mut wv, PlaneId::Y, 64..128, 0..64, 108);
    run_deblock(
        &mut wv,
        &deblock_blocks(16, 32),
        16,
        32,
        [true, false, false, false],
    );
    assert_eq!(
        (
            wv.reconstructed_sample(PlaneId::Y, 10, 32),
            wv.reconstructed_sample(PlaneId::Y, 120, 32),
            wv.reconstructed_sample(PlaneId::Y, 31, 32),
            wv.reconstructed_sample(PlaneId::Y, 95, 32)
        ),
        (Ok(100), Ok(108), Ok(100), Ok(108))
    );
    assert_smoothed_step(
        wv.reconstructed_sample(PlaneId::Y, 63, 32).unwrap(),
        wv.reconstructed_sample(PlaneId::Y, 64, 32).unwrap(),
        "luma vert",
    );

    let mut wh = yuv420_workspace(128, 128, 100);
    fill_rect(&mut wh, PlaneId::Y, 0..128, 64..128, 108);
    run_deblock(
        &mut wh,
        &deblock_blocks(32, 32),
        32,
        32,
        [false, true, false, false],
    );
    assert_eq!(
        (
            wh.reconstructed_sample(PlaneId::Y, 64, 10),
            wh.reconstructed_sample(PlaneId::Y, 64, 120),
            wh.reconstructed_sample(PlaneId::Y, 64, 59)
        ),
        (Ok(100), Ok(108), Ok(100))
    );
    assert_smoothed_step(
        wh.reconstructed_sample(PlaneId::Y, 64, 63).unwrap(),
        wh.reconstructed_sample(PlaneId::Y, 64, 64).unwrap(),
        "luma horiz",
    );

    let mut wc = yuv420_workspace(128, 64, 100);
    fill_rect(&mut wc, PlaneId::U, 32..64, 0..32, 108);
    run_deblock(
        &mut wc,
        &deblock_blocks(16, 32),
        16,
        32,
        [false, false, true, false],
    );
    assert_eq!(
        (
            wc.reconstructed_sample(PlaneId::U, 8, 16),
            wc.reconstructed_sample(PlaneId::U, 60, 16),
            wc.reconstructed_sample(PlaneId::V, 31, 16)
        ),
        (Ok(100), Ok(108), Ok(100))
    );
    assert_smoothed_step(
        wc.reconstructed_sample(PlaneId::U, 31, 16).unwrap(),
        wc.reconstructed_sample(PlaneId::U, 32, 16).unwrap(),
        "chroma pass",
    );

    let mut ws4 = yuv420_workspace(8, 16, 100);
    fill_rect(&mut ws4, PlaneId::U, 0..4, 4..8, 108);
    let sub8 = |r| DeblockBlock {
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
        &mut ws4,
        &[sub8(0), sub8(2)],
        4,
        2,
        [false, false, true, false],
    );
    assert_smoothed_step(
        ws4.reconstructed_sample(PlaneId::U, 1, 3).unwrap(),
        ws4.reconstructed_sample(PlaneId::U, 1, 4).unwrap(),
        "sub8 chroma",
    );
}

#[test]
#[expect(clippy::many_single_char_names)]
fn streamed_facts_lazy_mi_grid_and_lossless_grid_match_full_frame() {
    let (mi_rows, mi_cols, params) = (192, 32, filter([true; 4]));
    let (w, h) = (mi_cols * MI_SIZE, mi_rows * MI_SIZE);
    let (mut blocks, mut chroma, mut r, mut idx) = (Vec::new(), Vec::new(), 0, 0usize);
    while r < mi_rows {
        let bh = (if r == 124 { 8 } else { 4 }).min(mi_rows - r);
        let mut c = 0;
        while c < mi_cols {
            let bw = (if (r / 4 + c / 4) % 2 == 0 { 4 } else { 8 }).min(mi_cols - c);
            let tx = match (bw, bh) {
                (4, 4) => 2,
                (8, 4) => 10,
                (4, 8) => 9,
                _ => 3,
            };
            let b = DeblockBlock {
                r: r as u16,
                c: c as u16,
                n4w: bw as u8,
                n4h: bh as u8,
                tx,
                skip: idx.is_multiple_of(5),
                lossless: idx.is_multiple_of(17),
                qindex: 90 + ((idx * 13) % 120) as u16,
                prediction: prediction(r, c, tx as usize),
                sub_pu_size: None,
            };
            blocks.push(b);
            chroma.push(DeblockBlock {
                qindex: 80 + ((idx * 17) % 110) as u16,
                ..b
            });
            c += bw;
            idx += 1;
        }
        r += bh;
    }

    let mut expected = patterned_workspace(w, h, h);
    let lf = plane_facts(&blocks, None, (mi_rows, mi_cols));
    let cf = plane_facts(&blocks, Some(&chroma), (mi_rows, mi_cols));
    let mut dummy_st = DeblockGridStorage::default();
    let dummy_base = MiGridStorage::new(mi_cols, &mut dummy_st);
    for (plane, facts) in [(0, &lf), (1, &cf), (2, &cf)] {
        let grid = MiGrid {
            facts: Some(facts),
            ..MiGrid::new(&dummy_base, None, &blocks, &chroma)
        };
        with_plane_band(&mut expected, plane_index_to_id(plane), |band| {
            let mut edges = PassEdges::default();
            for pass in [0, 1] {
                let pp = PlanePass::active(
                    plane,
                    pass,
                    params,
                    DeblockQuantDeltas::ZERO,
                    BitDepth::Eight,
                    PixelFormat::Yuv420,
                    &(0..mi_rows),
                )
                .unwrap();
                let geom = PassGeometry {
                    mi_rows,
                    mi_cols,
                    tile_starts: None,
                    disable_loopfilters_across_tiles: false,
                    width: band.width,
                    height: band.height,
                };
                crate::test_support::with_auto_backend!(backend => {
                    edges.build(backend, &grid, &pp, &geom).unwrap();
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

    let mut batch_ws = patterned_workspace(w, h, h);
    let mut bs = source_from_workspace(&mut batch_ws);
    advance_plan(
        &mut prepare_plan(&blocks, &chroma, mi_rows, mi_cols, params, None, false).unwrap(),
        &mut bs,
        mi_rows,
        BitDepth::Eight,
    );
    copy_rows_to_workspace(&mut bs, &mut batch_ws);
    assert_ws_eq(&batch_ws, &expected);

    let mut streamed_ws = patterned_workspace(w, h, h);
    let mut ss = source_from_workspace(&mut streamed_ws);
    let mut sp = prepare_plan(&[], &[], mi_rows, mi_cols, params, None, false).unwrap();
    sp.arm_streamed_facts().unwrap();
    let (mut max_l, mut max_c) = (0, 0);
    run_streamed_sb_rows(&mut sp, &mut ss, mi_rows, &blocks, &chroma, |_, p| {
        max_l = max_l.max(p.records.blocks.len());
        max_c = max_c.max(p.records.chroma.len());
    });
    copy_rows_to_workspace(&mut ss, &mut streamed_ws);
    assert_ws_eq(&streamed_ws, &expected);
    assert_eq!((max_l, max_c), (0, 0));

    let (mr2, mc2) = (160, 32);
    let (w2, h2) = (mc2 * MI_SIZE, mr2 * MI_SIZE);
    let mut sub_params = filter([true; 4]);
    sub_params.allow_df_sub_pu = true;
    let plain = deblock_blocks(mr2, mc2);
    let mut ws_p = patterned_workspace(w2, h2, h2);
    let mut s_p = source_from_workspace(&mut ws_p);
    let mut p_p = prepare_plan(&plain, &plain, mr2, mc2, sub_params, None, false).unwrap();
    advance_plan(&mut p_p, &mut s_p, mr2, BitDepth::Eight);
    assert_eq!(
        (
            p_p.grid.cells.capacity(),
            p_p.chroma.as_ref().map_or(0, |g| g.cells.capacity())
        ),
        (0, 0)
    );

    let mut sub_b = plain.clone();
    for b in &mut sub_b {
        if b.r >= 96 && b.c < 16 {
            b.sub_pu_size = Some(DeblockSubPuSize::square(8));
        }
    }
    let mut exp_s = patterned_workspace(w2, h2, h2);
    let mut es = source_from_workspace(&mut exp_s);
    advance_plan(
        &mut prepare_plan(&sub_b, &sub_b, mr2, mc2, sub_params, None, false).unwrap(),
        &mut es,
        mr2,
        BitDepth::Eight,
    );
    copy_rows_to_workspace(&mut es, &mut exp_s);

    let mut act_s = patterned_workspace(w2, h2, h2);
    let mut asrc = source_from_workspace(&mut act_s);
    let mut aplan = prepare_plan(&[], &[], mr2, mc2, sub_params, None, false).unwrap();
    aplan.arm_streamed_facts().unwrap();
    run_streamed_sb_rows(&mut aplan, &mut asrc, mr2, &sub_b, &sub_b, |start, p| {
        assert_eq!(p.grid.cells.capacity() > 0, start >= 96);
    });
    copy_rows_to_workspace(&mut asrc, &mut act_s);
    assert_ws_eq(&act_s, &exp_s);

    let (mr3, mc3) = (80, 32);
    let (mut lb, mut cb) = (deblock_blocks(mr3, mc3), deblock_blocks(mr3, mc3));
    for (i, b) in lb.iter_mut().enumerate() {
        b.lossless = i % 7 == 0;
    }
    for (i, b) in cb.iter_mut().enumerate() {
        b.lossless = i % 11 == 0;
    }
    let exp_ll =
        crate::filters::lossless::LosslessBlockGrid::from_deblock_blocks(mr3, mc3, &lb, &cb)
            .unwrap();
    let mut lp = prepare_plan(&[], &[], mr3, mc3, filter([true; 4]), None, false).unwrap();
    lp.enable_lossless_grid(Default::default()).unwrap();
    lp.arm_streamed_facts().unwrap();
    let mut lws = patterned_workspace(mc3 * MI_SIZE, mr3 * MI_SIZE, mr3 * MI_SIZE);
    let mut lsrc = source_from_workspace(&mut lws);
    run_streamed_sb_rows(&mut lp, &mut lsrc, mr3, &lb, &cb, |_, _| {});
    let act_ll = lp.take_lossless_grid().expect("streamed lossless grid");
    assert_eq!(act_ll, exp_ll);
    assert!(
        act_ll.cdef_luma_lossless(lb[0].r as usize, lb[0].c as usize)
            && !act_ll.cdef_luma_lossless(lb[1].r as usize, lb[1].c as usize)
    );
    assert!(
        act_ll.cdef_chroma_lossless(cb[0].r as usize, cb[0].c as usize)
            && !act_ll.cdef_chroma_lossless(cb[1].r as usize, cb[1].c as usize)
    );
    assert!(lp.records.blocks.is_empty() && lp.records.chroma.is_empty());
}
