// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{
    GeneralIntraResidualErrorKind as Ek, IntraYMode, LumaCoeffBlock, TileBlockDecodedState,
};
use crate::filters::wienerns_lr::FilterRecordNeeds;
use crate::pipeline::general_intra::GeneralIntraReconScratch;
use crate::pipeline::reconstruct::new_general_intra_workspace;
use crate::prediction::intra_edge::IntraEdgeCtx;
use crate::tile::block_context::{BlockCtx, BlockRect, TxShape};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::symbol::Symbol;
use splot_core::tables::conversion::{NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, TX_HEIGHT_LOG2};
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DpcmDirection, IntraRectBlockSize, PixelFormat,
};

use PlaneId as Pl;
use RectChromaPlan as Rcp;
use RectLumaPlan as Rlp;
use ResidualReconstructionPlan as Rrp;
use SupportedChromaMode as Scm;

const B8: BitDepth = BitDepth::Eight;
const B10: BitDepth = BitDepth::Ten;

macro_rules! t_items {
    ($($i:item)*) => { $($i)* };
}

t_items! {
fn ctx_full((r, c, w4, h4): (usize, usize, usize, usize), (fw, fh): (usize, usize), bd: BitDepth, chroma: ChromaFormatIdc) -> BlockCtx {
    let tx = TxShape::from_luma_4x4(w4, h4).unwrap();
    BlockCtx::new(BlockRect::new(r, c, tx), fw, fh, bd, chroma)
}
fn bctx(r: usize, c: usize, w4: usize, h4: usize, bd: BitDepth) -> BlockCtx { ctx_full((r, c, w4, h4), (32, 32), bd, ChromaFormatIdc::Yuv420) }
fn empty_coeffs() -> LumaCoeffBlock { LumaCoeffBlock::empty(0, false) }
fn dc_uv() -> Rcp { Rcp::Mode(Scm::Dc, None) }
fn collect_planes(block_ctx: BlockCtx, input: ResidualPlanInput) -> Result<Vec<ResidualPlanePlan>, ResidualPlanError> {
    let mut planes = Vec::new();
    input.for_each_plan(block_ctx, &mut |p| { planes.push(p); Ok(()) })?;
    Ok(planes)
}
fn plane_of(planes: &[ResidualPlanePlan], id: Pl) -> Option<ResidualPlanePlan> { planes.iter().find(|p| p.plane_id == id).copied() }
fn dir_mrl(p_angle: u16, mrl_index: u8, above_mrl_index: u8, is_sb_boundary: bool, secondary_mrl: bool, use_tcq: bool) -> Rlp {
    Rlp::Directional { p_angle, mrl: Some(LumaMrlPlan { mrl_index, above_mrl_index, is_sb_boundary, secondary_mrl }), use_tcq }
}
fn rect_planes(block_ctx: BlockCtx, luma_plan: Rlp, chroma_plan: Option<Rcp>, luma_fsc_mode: bool, luma_lossless_tx_size: Option<usize>, lossless: bool) -> Vec<ResidualPlanePlan> {
    collect_planes(block_ctx, ResidualPlanInput::Rect { luma_plan, chroma_plan, luma_fsc_mode, luma_lossless_tx_size, lossless }).unwrap()
}
fn dc_planes(block_ctx: BlockCtx, chroma_plan: Option<Rcp>, luma_fsc_mode: bool, lossless: bool) -> Vec<ResidualPlanePlan> {
    rect_planes(block_ctx, Rlp::Dc { use_tcq: false }, chroma_plan, luma_fsc_mode, None, lossless)
}
fn y_plane_of(block_ctx: BlockCtx, luma_plan: Rlp) -> ResidualPlanePlan {
    plane_of(&rect_planes(block_ctx, luma_plan, None, false, None, false), Pl::Y).unwrap()
}
fn pos_blk(x: u16, y: u16, tx_size: u8) -> PositionedLumaCoeffBlock {
    PositionedLumaCoeffBlock::new(x as usize, y as usize, tx_size.into(), false, empty_coeffs()).unwrap()
}
fn write_y(ws: &mut CurrentFrameWorkspace<u8>, x: usize, y: usize, lw: u8, lh: u8, data: &[u8]) {
    ws.write_rect_block_with(crate::test_support::test_backend(), Pl::Y, x, y, IntraRectBlockSize::new(lw, lh).unwrap(), data).unwrap();
}

#[test]
fn plans_shapes_bounds_and_invariants() {
    for (w4, h4, bd, plane, exp) in [
        (16, 16, B8, Pl::Y, (6, 6)), (16, 16, B10, Pl::U, (5, 5)),
        (16, 8, B8, Pl::Y, (6, 5)), (16, 8, B10, Pl::U, (5, 4)),
    ] {
        let p = plane_of(&dc_planes(bctx(0, 0, w4, h4, bd), Some(dc_uv()), false, false), plane).unwrap();
        assert_eq!((p.tx.width_log2(), p.tx.height_log2()), exp);
    }

    let dc_uv_p = dc_planes(bctx(0, 0, 16, 16, B10), Some(dc_uv()), true, false);
    assert!(plane_of(&dc_uv_p, Pl::Y).unwrap().fsc_mode);
    let p = plane_of(&dc_uv_p, Pl::U).unwrap();
    assert_eq!(p.reconstruction, Rrp::Rect { use_tcq: false });
    assert!(!p.fsc_mode && p.txb_skip_fsc_mode);

    let dpcm_uv = dc_planes(bctx(0, 0, 16, 16, B8), Some(Rcp::Mode(Scm::Vertical, Some(DpcmDirection::Vertical))), false, false);
    assert_eq!(plane_of(&dpcm_uv, Pl::U).unwrap().reconstruction, Rrp::Chroma { mode: Scm::Vertical, dpcm: Some(DpcmDirection::Vertical) });

    let cp = collect_planes(bctx(0, 6, 2, 2, B8), ResidualPlanInput::Chroma { chroma_plan: Rcp::Mode(Scm::Dc, None), lossless_luma_fsc: true }).unwrap();
    let p = plane_of(&cp, Pl::U).unwrap();
    assert!(cp.len() == 1 && !p.fsc_mode && !p.txb_skip_fsc_mode && p.force_idtx);
    let mut coeffs = empty_coeffs();
    p.apply_reconstruction_tx_type(&mut coeffs);
    assert_eq!(coeffs.plane_tx_type(), IDTX);

    let large = dc_planes(bctx(0, 0, 32, 16, B10), None, false, false);
    assert_eq!(large.len(), 2);
    assert!(large.iter().all(|p| (p.tx.width4(), p.tx.height4()) == (16, 16) && !p.tx_fills_residual_block() && (p.residual.width4(), p.residual.height4()) == (32, 16)));

    for (&w4, &h4) in NUM_4X4_BLOCKS_WIDE.iter().zip(&NUM_4X4_BLOCKS_HIGH) {
        let (w4, h4) = (w4 as usize, h4 as usize);
        let blk = BlockRect::new(0, 0, TxShape::from_luma_4x4(w4, h4).unwrap());
        for chroma in [ChromaFormatIdc::Yuv420, ChromaFormatIdc::Yuv422, ChromaFormatIdc::Yuv444] {
            for lossless in [false, true] {
                let c = BlockCtx::new(blk, w4, h4, B8, chroma).with_chroma_ref(blk);
                for p in dc_planes(c, Some(dc_uv()), false, lossless) {
                    let i = usize::from(p.tx_size);
                    assert_eq!((TX_WIDTH_LOG2[i], TX_HEIGHT_LOG2[i]), (p.tx.width_log2() as i32, p.tx.height_log2() as i32));
                }
            }
        }
    }
    let dc_rect = || ResidualPlanInput::Rect { luma_plan: Rlp::Dc { use_tcq: false }, chroma_plan: Some(dc_uv()), luma_fsc_mode: false, luma_lossless_tx_size: None, lossless: false };
    let make = |at, w4, h4| collect_planes(ctx_full((at, at, w4, h4), (at + w4, at + h4), B8, ChromaFormatIdc::Yuv444), dc_rect());
    assert_eq!(make(16383, 1, 1).unwrap()[0].x, 65532);
    assert_eq!(make(16384, 1, 1), Err(ResidualPlanError::InvalidGeometry));
    assert_eq!(make(0, 64, 64).unwrap().len(), 32);
    assert!(TxShape::from_luma_4x4(65, 64).is_none());
    assert_eq!(make(0, 128, 64), Err(ResidualPlanError::InvalidGeometry));

    let partial = collect_planes(BlockCtx::new(BlockRect::new(0, 0, TxShape::from_luma_4x4(64, 64).unwrap()), 66, 34, B8, ChromaFormatIdc::Yuv420), dc_rect()).unwrap();
    let luma: Vec<_> = partial.iter().filter(|p| p.plane_id == Pl::Y).collect();
    assert!(dc_planes(bctx(32, 0, 1, 1, B10), None, false, false).is_empty());
    assert!(luma.len() == 12 && luma.iter().all(|p| p.y < 34 * 4));
    assert_eq!(partial.iter().filter(|p| p.plane_id != Pl::Y).count(), 4);

    assert!(splot_recon::tx_size_index(7, 7).is_err() && splot_recon::tx_size_index(8, 8).is_err());
    let max_plane_bytes = if cfg!(feature = "block-evidence") { 112 } else { 72 };
    assert!(core::mem::size_of::<ParsedResidualPlane>() <= max_plane_bytes && !core::mem::needs_drop::<ParsedResidualPlane>() && !core::mem::needs_drop::<PositionedLumaCoeffBlock>());
}

#[test]
fn deblock_recorder_and_chroma_ref_and_chunk_ordering() {
    let tx_8x8 = splot_recon::tx_size_index(3, 3).unwrap();
    let (mut blocks, mut chroma_blocks, mut tx_skip_records) = (Vec::new(), crate::filters::deblock::ChromaDeblockRecords::default(), Vec::new());
    let mut rec = DeblockRecorder {
        needs: FilterRecordNeeds::ALL, blocks: &mut blocks, chroma_blocks: &mut chroma_blocks,
        tx_skip_records: &mut tx_skip_records, block_r: 0, block_c: 0, chroma_subsampling: (1, 0), qindex: 37, lossless: true,
    };
    rec.record_chroma_unit(Pl::U, 0, 8, tx_8x8);
    rec.record_chroma_unit(Pl::U, 8, 8, tx_8x8);
    rec.record_chroma_unit(Pl::V, 0, 8, tx_8x8);
    assert_eq!(chroma_blocks.len(), 2);
    let (c0, c1) = (&chroma_blocks[0], &chroma_blocks[1]);
    assert_eq!((c0.c, c1.c, c1.n4w, c1.r, c1.n4h, c0.qindex, c0.lossless()), (0, 4, 4, 2, 2, 37, true));

    let cfl = Rcp::Cfl { params: CflParams::DerivedAlpha, cfl_ds_filter_index: 0, sb_mib: 16 };
    let bc = bctx(0, 0, 32, 16, B10);
    let coords = |ps: &[ResidualPlanePlan]| ps.iter().map(|p| (p.plane_id, p.x, p.y)).collect::<Vec<_>>();
    for (chroma, defer) in [(cfl, true), (dc_uv(), false)] {
        let planes = dc_planes(bc, Some(chroma), false, false);
        assert_eq!(coords(&planes), [(Pl::Y, 0, 0), (Pl::U, 0, 0), (Pl::Y, 64, 0)]);
        assert!(planes.iter().filter(|p| p.plane_id != Pl::Y).all(|p| p.defer_reconstruction == defer));
        if defer {
            let u = plane_of(&planes, Pl::U).unwrap();
            assert_eq!(u.transform_unit_plan(&pos_blk(u.x, u.y, TX_4X4 as u8)).unwrap().reconstruction, u.reconstruction);
        }
    }

    let c444 = ctx_full((0, 0, 64, 64), (64, 64), B10, ChromaFormatIdc::Yuv444);
    assert_eq!(dc_planes(c444, Some(cfl), false, false).iter().filter(|p| p.defer_reconstruction).count(), 16);
    let order: Vec<_> = dc_planes(c444, None, false, false).iter().map(|p| (p.x / 64, p.y / 64)).collect();
    assert_eq!(order, [(0, 0), (1, 0), (0, 1), (1, 1), (2, 0), (3, 0), (2, 1), (3, 1), (0, 2), (1, 2), (0, 3), (1, 3), (2, 2), (3, 2), (2, 3), (3, 3)]);

    let cref1 = bctx(1, 11, 1, 1, B8).with_chroma_ref(BlockRect::new(0, 10, TxShape::from_luma_4x4(2, 2).unwrap()));
    let u1 = plane_of(&dc_planes(cref1, Some(Rcp::Mode(Scm::Paeth, None)), false, false), Pl::U).unwrap();
    assert_eq!((u1.x, u1.y, u1.tx.width_log2(), u1.tx.height_log2()), (20, 0, 2, 2));

    let cref2 = bctx(23, 19, 1, 1, B8).with_chroma_ref(BlockRect::new(22, 16, TxShape::from_luma_4x4(4, 2).unwrap()));
    let u2 = plane_of(&rect_planes(cref2, Rlp::Dc { use_tcq: false }, Some(dc_uv()), true, Some(0), true), Pl::U).unwrap();
    assert_eq!((u2.x, u2.y, u2.tx.width4(), u2.tx.height4(), u2.txb_skip_fsc_mode), (32, 44, 2, 1, true));

    let p444 = dc_planes(ctx_full((0, 0, 32, 16), (32, 32), B8, ChromaFormatIdc::Yuv444), Some(dc_uv()), false, false);
    assert_eq!(coords(&p444), [(Pl::Y, 0, 0), (Pl::U, 0, 0), (Pl::Y, 64, 0), (Pl::U, 64, 0)]);

    let p_ll = dc_planes(bctx(0, 0, 32, 16, B8), Some(Rcp::Mode(Scm::D45, None)), false, true);
    assert_eq!(coords(&p_ll), [(Pl::Y, 0, 0), (Pl::U, 0, 0), (Pl::Y, 64, 0), (Pl::U, 32, 0)]);
}

fn reconstruct(bc: BlockCtx, ws: &mut CurrentFrameWorkspace<u8>, bd: &mut TileBlockDecodedState, plane: ResidualPlanePlan, kind: ParsedResidualPlaneKind, units: &[PositionedLumaCoeffBlock], maps: &[u8]) -> Result<(), GeneralIntraResidualError> {
    let mut step = reconstruct_dispatch::ReconStep {
        backend: crate::test_support::test_backend(), frame: bc.frame(), scratch: &mut GeneralIntraReconScratch::default(), workspace: ws,
        qindex: 0, intra_edge: IntraEdgeCtx { enable_ibp: false, enable_intra_edge_filter: false, above_smooth: false, left_smooth: false, chroma_above_smooth: false, chroma_left_smooth: false }, luma_context: LumaTransformTypeContext::new(IntraYMode::Dc, 0),
    };
    ParsedResidualPlane { plane, kind }.reconstruct(&mut step, bd, &[], units, maps)
}

#[test]
fn mrl_directional_and_palette_unit_replanning() {
    let c = ctx_full((32, 0, 16, 32), (64, 64), B10, ChromaFormatIdc::Yuv420);
    let planes = rect_planes(c, dir_mrl(157, 3, 0, true, false, false), None, false, None, false);
    assert_eq!((planes[0].y, planes[0].reconstruction), (128, Rrp::Luma(dir_mrl(157, 3, 0, true, false, false))));
    assert_eq!((planes[1].y, planes[1].reconstruction), (192, Rrp::Luma(dir_mrl(157, 3, 3, false, false, false))));

    let lc45 = LumaTransformTypeContext::with_mrl_indices(IntraYMode::D45, 2, 2, None);
    for sec in [false, true] {
        let base = dir_mrl(50, 2, 0, true, sec, true);
        assert_eq!(y_plane_of(bctx(0, 0, 4, 8, B8), base).unit_directional_replan(lc45), Rrp::Luma(dir_mrl(230, 2, 0, true, sec, true)));
        assert_eq!(y_plane_of(bctx(0, 0, 8, 8, B8), base).unit_directional_replan(lc45), Rrp::Luma(dir_mrl(50, 2, 0, true, sec, true)));
    }
    let lc203 = LumaTransformTypeContext::with_mrl_indices(IntraYMode::D203, 2, 1, None);
    let p203 = y_plane_of(bctx(0, 0, 8, 4, B8), dir_mrl(210, 1, 0, true, true, false));
    assert_eq!(p203.unit_directional_replan(lc203), Rrp::Luma(dir_mrl(30, 1, 0, true, true, false)));

    let tx16 = splot_recon::tx_size_index(4, 4).unwrap() as u8;
    let mid_unit = y_plane_of(bctx(0, 0, 8, 8, B8), dir_mrl(135, 3, 0, true, true, false)).transform_unit_plan(&pos_blk(0, 16, tx16)).unwrap();
    let lc135 = LumaTransformTypeContext::with_mrl_indices(IntraYMode::D135, 0, 3, None);
    assert_eq!(mid_unit.unit_directional_replan(lc135), Rrp::Luma(dir_mrl(135, 3, 3, false, true, false)));

    let cd_ctx = bctx(0, 0, 4, 16, B10);
    let cd_chroma = Some(Rcp::Directional { mode: Scm::D67, angle_delta_uv: 0, dpcm: None });
    let cu = plane_of(&dc_planes(cd_ctx, cd_chroma, false, true), Pl::U).unwrap();
    let dc_lc = LumaTransformTypeContext::new(IntraYMode::Dc, 0);
    assert_eq!(cu.unit_directional_replan(dc_lc), Rrp::ChromaOneSided(247, None));
    assert_eq!(cu.transform_unit_plan(&pos_blk(cu.x, cu.y, TX_4X4 as u8)).unwrap().unit_directional_replan(dc_lc), Rrp::ChromaOneSided(67, None));

    let palette = LumaPalette::from_size_symbol(Symbol::new(2), [16, 64, 128, 240, 0, 0, 0, 0]);
    let pp_ctx = bctx(2, 3, 16, 16, B8);
    let plane = y_plane_of(pp_ctx, Rlp::Palette { palette, use_tcq: false });
    let (pw, ph) = (1usize << plane.tx.width_log2(), 1usize << plane.tx.height_log2());
    let mut ws = new_general_intra_workspace::<u8>(128, 128, B8, PixelFormat::Yuv420).unwrap();
    let mut bd = TileBlockDecodedState::new(3, 1, 1, 32, 32, 32).unwrap();
    let mut maps = vec![255; 16];
    maps.extend((0..pw * ph).map(|i| ((i % pw + i / pw) % 4) as u8));
    let parent = core::num::NonZeroU32::new(17);
    for tx_size in 0..TX_WIDTH_LOG2.len() {
        let (lw, lh) = tx_size_log2(tx_size).unwrap();
        assert_eq!(splot_recon::tx_size_index(lw, lh), Ok(tx_size));
        let (w, h) = (1usize << lw, 1usize << lh);
        let (lx, ly) = (if w == pw { 0 } else { 4 }, if h == ph { 0 } else { 8 });
        let coeff = pos_blk(plane.x + lx as u16, plane.y + ly as u16, tx_size as u8);
        let unit = plane.transform_unit_plan(&coeff).unwrap();
        assert_eq!(unit.reconstruction, plane.reconstruction);
        let kind = ParsedResidualPlaneKind::Units { range: 0..1, palette_color_map: parent };
        reconstruct(pp_ctx, &mut ws, &mut bd, plane, kind, &[coeff], &maps).unwrap();
        for row in 0..h {
            for col in 0..w {
                let index = maps[16 + (ly + row) * pw + lx + col];
                assert_eq!(ws.reconstructed_sample(Pl::Y, unit.x as usize + col, unit.y as usize + row), Ok(palette.colors()[index as usize] as u8));
            }
        }
    }
    maps[16] = 4;
    let kind = ParsedResidualPlaneKind::Units { range: 0..1, palette_color_map: parent };
    assert!(matches!(reconstruct(pp_ctx, &mut ws, &mut bd, plane, kind, &[pos_blk(plane.x, plane.y, 0)], &maps).map_err(GeneralIntraResidualError::into_kind), Err(Ek::PaletteColorIndex { color_index: 4, .. })));
    let (px, py) = (plane.x as usize, plane.y as usize);
    assert!(plane.palette_color_map(&maps[..maps.len() - 1], parent.unwrap()).is_err());
    for (x, y, exp_ctx) in [(px - 1, py, "palette transform X origin"), (px, py - 1, "palette transform Y origin"), (px + pw, py, "palette transform extent")] {
        let r = plane.palette_unit_origin(&plane.transform_unit_plan(&pos_blk(x as u16, y as u16, 0)).unwrap());
        assert!(matches!(r.map_err(GeneralIntraResidualError::into_kind), Err(Ek::InvalidReconstructionState { context }) if context == exp_ctx));
    }

    let at = |x, y| PositionedLumaCoeffBlock::new(x, y, 0, false, empty_coeffs());
    assert!(at(65_535, 65_535).is_ok() && at(65_536, 0).is_err() && at(0, 65_536).is_err());
    let sy = y_plane_of(bctx(0, 0, 16, 16, B8), Rlp::Smooth { mode: IntraSmoothMode::Smooth, use_tcq: false });
    assert!(matches!(sy.transform_unit_plan(&pos_blk(4, 4, u8::MAX)).map_err(GeneralIntraResidualError::into_kind), Err(Ek::TransformPartitionGeometry { table: "Tx_Width_Log2", index: 255 })));
}

#[test]
fn lossless_chroma_units_publication_clipped_partition_and_tile_top_masking() {
    let u_plane = plane_of(&dc_planes(bctx(0, 0, 4, 4, B8), Some(dc_uv()), false, true), Pl::U).unwrap();
    let y_plane = y_plane_of(bctx(0, 0, 16, 16, B8), Rlp::Dc { use_tcq: false });
    let split = |plan: ResidualPlanePlan, count: u16| {
        let units: Vec<_> = (0..count).map(|x| pos_blk(x, 0, 0)).collect();
        plan.units_by_plane(&units).map(|(id, units)| (id, units.iter().map(|u| u.x).collect::<Vec<_>>())).collect::<Vec<_>>()
    };
    assert_eq!(split(u_plane, 4), [(Pl::U, vec![0, 1]), (Pl::V, vec![2, 3])]);
    assert_eq!(split(y_plane, 3), [(Pl::Y, vec![0, 1, 2])]);
    assert!(split(u_plane, 0).is_empty());

    let plain = || ParsedResidualPlaneKind::Luma { coeffs: empty_coeffs(), palette_color_map: None };
    let mut bd = TileBlockDecodedState::new(3, 1, 1, 32, 32, 32).unwrap();
    bd.clear_superblock(0, 0);
    let mut frame = new_general_intra_workspace::<u8>(128, 128, B8, PixelFormat::Yuv420).unwrap();
    let later = bctx(16, 0, 16, 16, B8);
    for (width, expected) in [(16, 0), (32, 16)] {
        let ctx = bctx(0, 32 - width, width, 16, B8);
        let chunk = *dc_planes(ctx, None, false, false).last().unwrap();
        reconstruct(ctx, &mut frame, &mut bd, chunk, plain(), &[], &[]).unwrap();
        assert_eq!(later.neighbours(Pl::Y, Some(&bd)).num_above_right(), expected);
    }

    let bc = ctx_full((8, 8, 16, 16), (16, 16), B8, ChromaFormatIdc::Yuv420);
    let plane = y_plane_of(bc, Rlp::Dc { use_tcq: false });
    let tx32 = splot_recon::tx_size_index(5, 5).unwrap();
    let (mut d_blocks, mut c_blocks, mut skips, mut units) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut deblock = DeblockRecorder {
        needs: FilterRecordNeeds::ALL, blocks: &mut d_blocks, chroma_blocks: &mut c_blocks,
        tx_skip_records: &mut skips, block_r: 8, block_c: 8, chroma_subsampling: (1, 1), qindex: 0, lossless: false,
    };
    for (x, y) in [(32, 32), (64, 32), (32, 64), (64, 64)] {
        if x < 64 && y < 64 {
            plane_execution::retain_unit(&mut units, &mut deblock, Pl::Y, pos_blk(x, y, tx32 as u8), tx_size_log2(tx32).unwrap());
        }
    }
    assert_eq!((units.len(), d_blocks.len(), skips.len()), (1, 1, 1));
    let db = &d_blocks[0];
    assert_eq!((db.r, db.c, db.n4w, db.n4h, usize::from(db.tx)), (8, 8, 8, 8, tx32));

    let mut ws = new_general_intra_workspace::<u8>(96, 96, B8, PixelFormat::Yuv420).unwrap();
    write_y(&mut ws, 32, 28, 5, 2, &[192; 128]);
    write_y(&mut ws, 28, 32, 2, 5, &[64; 128]);
    let (mut decoded, mut exp_decoded) = (TileBlockDecodedState::new(3, 1, 1, 16, 24, 24).unwrap(), TileBlockDecodedState::new(3, 1, 1, 16, 24, 24).unwrap());
    decoded.clear_superblock(0, 0);
    exp_decoded.clear_superblock(0, 0);
    exp_decoded.set_transform(0, 32, 32, 8, 8);
    reconstruct(bc, &mut ws, &mut decoded, plane, ParsedResidualPlaneKind::Units { range: 0..1, palette_color_map: None }, &units, &[]).unwrap();
    assert_eq!(decoded, exp_decoded);
    assert_eq!((ws.reconstructed_sample(Pl::Y, 32, 32), ws.reconstructed_sample(Pl::Y, 63, 63), ws.reconstructed_sample(Pl::Y, 64, 32)), (Ok(128), Ok(128), Ok(0)));

    let tile_top_samples = |luma_plan: Rlp, above: u8| -> Vec<u8> {
        let tc = ctx_full((2, 2, 2, 2), (16, 16), B8, ChromaFormatIdc::Yuv420).with_tile_bounds(2, 0, 16);
        let mut tws = new_general_intra_workspace::<u8>(64, 64, B8, PixelFormat::Yuv420).unwrap();
        write_y(&mut tws, 8, 4, 3, 2, &[above; 32]);
        let left: Vec<u8> = [40u8, 45, 50, 55, 60, 65, 70, 75].into_iter().flat_map(|v| [v; 4]).collect();
        write_y(&mut tws, 4, 8, 2, 3, &left);
        let mut tbd = TileBlockDecodedState::new(3, 1, 1, 16, 16, 16).unwrap();
        reconstruct(tc, &mut tws, &mut tbd, y_plane_of(tc, luma_plan), plain(), &[], &[]).unwrap();
        (0..8).flat_map(|r| (0..8).map(move |c| (r, c))).map(|(r, c)| tws.reconstructed_sample(Pl::Y, 8 + c, 8 + r).unwrap()).collect()
    };
    let sm_v = Rlp::Smooth { mode: IntraSmoothMode::SmoothVertical, use_tcq: false };
    for plan in [Rlp::Dc { use_tcq: false }, sm_v] {
        assert_eq!(tile_top_samples(plan, 7), tile_top_samples(plan, 240));
    }
    let (mut sc16, mut coeff, mut le8, bc10) = (GeneralIntraReconScratch::<u16>::default(), LumaCoeffBlock::empty(0, false), [[15u8; 3]; 16], bctx(0, 0, 2, 2, B10));
    ((le8[0][0], le8[1][0]), (coeff.eob, coeff.quant_len, coeff.zero_tail)) = ((0, 15), (8, 8, 56));
    let (_qm, p10, bd10) = (crate::codec_shared::tile_payload::general_intra_residual::FrameQmScope::install(Some(splot_recon::QmFrameLevels { levels_gt8: [15; 3], levels_le8: le8 })), y_plane_of(bc10, Rlp::Dc { use_tcq: false }), TileBlockDecodedState::default());
    let mut run_seg = |seg| {
        let (_s, mut ws) = (crate::codec_shared::tile_payload::general_intra_residual::FrameQmSegmentScope::install(seg), new_general_intra_workspace(32, 32, B10, PixelFormat::Yuv420).unwrap());
        let mut step = reconstruct_dispatch::ReconStep { backend: crate::test_support::test_backend(), frame: bc10.frame(), scratch: &mut sc16, workspace: &mut ws, qindex: 180, intra_edge: IntraEdgeCtx { enable_ibp: false, enable_intra_edge_filter: false, above_smooth: false, left_smooth: false, chroma_above_smooth: false, chroma_left_smooth: false }, luma_context: LumaTransformTypeContext::new(IntraYMode::Dc, 0) };
        crate::codec_shared::CodecSample::reconstruct_intra_block(&p10, &mut step, &bd10, crate::codec_shared::tile_payload::general_intra_residual::CoeffBlock::new(&coeff, &[0, 0, 0, 0, 0, 0, 0, 16]).unwrap(), None).unwrap();
        ws.reconstructed_sample(Pl::Y, 0, 0).unwrap()
    };
    assert_ne!(run_seg(0), run_seg(1));
}
}
