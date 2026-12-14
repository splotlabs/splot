// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::TileBlockDecodedState;
use crate::pipeline::reconstruct::{
    SmoothIntraPredictionRequest, new_general_intra_workspace,
    predict_intra_smooth_over_available_edges_into,
};
use splot_recon::{IntraRectBlockSize as RectSz, IntraSmoothMode, PixelFormat};

fn ctx(r: usize, c: usize, w: usize, h: usize) -> BlockCtx {
    let tx = TxShape::from_luma_4x4(w, h).unwrap();
    BlockCtx::new(
        BlockRect::new(r, c, w, h),
        tx,
        32,
        32,
        BitDepth::Eight,
        ChromaFormatIdc::Yuv420,
    )
}
fn check_pb(c: &BlockCtx, pl: PlaneId, xy: (usize, usize), sz4: (usize, usize), log2: (u32, u32)) {
    let b = c.plane_block(pl);
    assert_eq!(
        (b.x(), b.y(), b.width4(), b.height4()),
        (xy.0, xy.1, sz4.0, sz4.1)
    );
    assert_eq!((b.tx().width_log2(), b.tx().height_log2()), log2);
}

#[test]
fn chroma_corner_counts_follow_large_transform_dimension_caps() {
    for (pl, w, h, exp) in [
        (PlaneId::U, 6, 6, (0, 0)),
        (PlaneId::U, 6, 5, (0, 9)),
        (PlaneId::V, 5, 6, (7, 0)),
        (PlaneId::V, 5, 5, (7, 9)),
        (PlaneId::Y, 6, 6, (7, 9)),
    ] {
        assert_eq!(normalize_intra_corner_counts(pl, w, h, 7, 9), exp);
    }
}

#[test]
fn large_chroma_smooth_repeats_top_edge_instead_of_decoded_above_right() {
    let tx = TxShape::from_luma_4x4(16, 16).unwrap();
    let bctx = BlockCtx::new(
        BlockRect::new(16, 0, 16, 16),
        tx,
        32,
        32,
        BitDepth::Ten,
        ChromaFormatIdc::Yuv444,
    );
    let mut dec = TileBlockDecodedState::new(3, 0, 0, 16, 32, 32).unwrap();
    dec.clear_superblock(16, 0);
    assert_eq!(dec.count_top_right_avail(1, 0, 0, 16), 16);
    let nb = bctx.neighbours_from_block_decoded(PlaneId::U, &dec);
    assert_eq!(nb.num_above_right(), 0);

    let mut ws =
        new_general_intra_workspace::<u16>(128, 128, BitDepth::Ten, PixelFormat::Yuv444).unwrap();
    let be = crate::test_support::test_backend();
    ws.write_rect_block_with(
        be,
        PlaneId::U,
        0,
        60,
        RectSz::new(6, 2).unwrap(),
        &[510; 256],
    )
    .unwrap();
    ws.write_rect_block_with(
        be,
        PlaneId::U,
        64,
        60,
        RectSz::new(2, 2).unwrap(),
        &[511; 16],
    )
    .unwrap();
    let mut pred = vec![0; 4096];
    let req = SmoothIntraPredictionRequest {
        plane_id: PlaneId::U,
        x: 0,
        y: 64,
        block_size: RectSz::new(6, 6).unwrap(),
        mode: IntraSmoothMode::SmoothHorizontal,
        available_left_samples: None,
        available_above_samples: Some(64),
        num4_above_right: nb.num_above_right(),
        num4_below_left: nb.num_below_left(),
        bit_depth: BitDepth::Ten,
    };
    predict_intra_smooth_over_available_edges_into(be, &ws, req, &mut pred).unwrap();
    assert!(pred.iter().all(|&s| s == 510));
}

#[test]
fn large_chroma_smooth_corner_cap_fixture_decodes_to_oracle() {
    let fx = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-chroma-corner-cap-256x256-q140.ivf"
    );
    let crate::pipeline::PipelineDecodedFrame::Eight(fr) =
        crate::pipeline::decode_frame_from_plan(fx, &crate::DecodeOptions::default()).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(
        crate::test_support::frame_digest(&fr),
        "9d1331b7f113bcd0de59adfd04681009dd8a8c03b18d7ddbd651058fb406435c"
    );
}

#[test]
fn plane_geometry_block_sizes_edges_and_tile_bounds() {
    let side4 = 1 << 14;
    let fr = FrameTileCtx::new(side4, side4, BitDepth::Ten, ChromaFormatIdc::Yuv422);
    let (r1, s1) = (
        BlockRect::new(side4 - 1, side4 - 1, 1, 1),
        TxShape::from_luma_4x4(1, 1).unwrap(),
    );
    let (y, uv) = (
        fr.plane_block(r1, s1, PlaneId::Y),
        fr.plane_block(r1, s1, PlaneId::U),
    );
    assert_eq!((y.x(), y.y(), uv.x(), uv.y()), (65532, 65532, 32766, 65532));

    for i in 0..MI_WIDTH_LOG2.len() {
        let bs = BlockSize::new(i).unwrap();
        let tx = TxShape::from_av2_block_size(bs);
        assert_eq!(
            (tx.width4(), tx.height4()),
            (bs.num_4x4_wide(), bs.num_4x4_high())
        );
    }
    assert!(BlockSize::new(MI_WIDTH_LOG2.len()).is_err());

    let nb_t = |n: NeighbourAvailability| {
        (
            n.has_above(),
            n.has_left(),
            n.num_above_right(),
            n.num_below_left(),
        )
    };
    for (c, exp) in [
        (ctx(0, 0, 16, 16), (false, false, 16, 0)),
        (ctx(0, 16, 16, 16), (false, true, 0, 0)),
        (ctx(16, 0, 16, 16), (true, false, 16, 0)),
        (ctx(16, 16, 16, 16), (true, true, 0, 0)),
        (ctx(8, 8, 8, 8), (true, true, 8, 0)),
        (ctx(24, 8, 8, 8), (true, true, 8, 0)),
        (
            ctx(0, 16, 16, 16).with_tile_bounds(0, 16, 32),
            (false, false, 0, 0),
        ),
        (
            ctx(8, 16, 8, 8).with_tile_bounds(0, 16, 24),
            (true, false, 0, 0),
        ),
    ] {
        assert_eq!(nb_t(c.neighbours(PlaneId::Y)), exp);
    }

    let scaled = ctx(8, 16, 16, 8);
    check_pb(&scaled, PlaneId::Y, (64, 32), (16, 8), (6, 5));
    check_pb(&scaled, PlaneId::U, (32, 16), (8, 4), (5, 4));
    check_pb(&ctx(0, 0, 1, 1), PlaneId::U, (0, 0), (1, 1), (2, 2));
    let cref = ctx(24, 207, 1, 4).with_chroma_ref(
        BlockRect::new(24, 206, 2, 4),
        TxShape::from_luma_4x4(2, 4).unwrap(),
    );
    check_pb(&cref, PlaneId::Y, (828, 96), (1, 4), (2, 4));
    check_pb(&cref, PlaneId::U, (412, 48), (1, 2), (2, 3));

    let mut bd = TileBlockDecodedState::new(3, 1, 1, 16, 32, 32).unwrap();
    bd.clear_superblock(0, 0);
    bd.set_block(0, 0, 8, 8, 8);
    assert_eq!(
        nb_t(ctx(8, 0, 8, 8).neighbours_from_block_decoded(PlaneId::Y, &bd)),
        (true, false, 8, 0)
    );
}
