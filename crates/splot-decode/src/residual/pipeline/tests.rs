// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{IntraYMode, LumaCoeffBlock, TileBlockDecodedState};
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

fn ctx_full(
    (r, c, w4, h4): (usize, usize, usize, usize),
    (fw, fh): (usize, usize),
    bd: BitDepth,
    chroma: ChromaFormatIdc,
) -> BlockCtx {
    let tx = TxShape::from_luma_4x4(w4.min(64), h4.min(64)).unwrap();
    BlockCtx::new(BlockRect::new(r, c, w4, h4), tx, fw, fh, bd, chroma)
}

fn bctx(r: usize, c: usize, w4: usize, h4: usize, bd: BitDepth) -> BlockCtx {
    ctx_full((r, c, w4, h4), (32, 32), bd, ChromaFormatIdc::Yuv420)
}

fn empty_coeffs() -> LumaCoeffBlock {
    LumaCoeffBlock::empty(0, false)
}

fn dc_uv() -> Rcp {
    Rcp::Mode(Scm::Dc, None)
}

fn collect_planes(
    block_ctx: BlockCtx,
    input: ResidualPlanInput,
) -> Result<Vec<ResidualPlanePlan>, ResidualPlanError> {
    let mut planes = Vec::new();
    input.for_each_plane(block_ctx, &mut |p| {
        planes.push(p);
        Ok(())
    })?;
    Ok(planes)
}

fn plane_of(planes: &[ResidualPlanePlan], id: Pl) -> Option<ResidualPlanePlan> {
    planes.iter().find(|p| p.plane_id == id).copied()
}

fn dir_mrl(
    p_angle: u16,
    mrl_index: u8,
    above_mrl_index: u8,
    is_sb_boundary: bool,
    secondary_mrl: bool,
    use_tcq: bool,
) -> Rlp {
    Rlp::Directional {
        p_angle,
        mrl: Some(LumaMrlPlan {
            mrl_index,
            above_mrl_index,
            is_sb_boundary,
            secondary_mrl,
        }),
        use_tcq,
    }
}

fn rect_planes(
    block_ctx: BlockCtx,
    luma_plan: Rlp,
    chroma_plan: Option<Rcp>,
    luma_fsc_mode: bool,
    luma_lossless_tx_size: Option<usize>,
    lossless: bool,
) -> Vec<ResidualPlanePlan> {
    let input = ResidualPlanInput::Rect {
        luma_plan,
        chroma_plan,
        luma_fsc_mode,
        luma_lossless_tx_size,
        lossless,
    };
    collect_planes(block_ctx, input).unwrap()
}

fn dc_planes(
    block_ctx: BlockCtx,
    chroma_plan: Option<Rcp>,
    luma_fsc_mode: bool,
    lossless: bool,
) -> Vec<ResidualPlanePlan> {
    rect_planes(
        block_ctx,
        Rlp::Dc { use_tcq: false },
        chroma_plan,
        luma_fsc_mode,
        None,
        lossless,
    )
}

fn y_plane_of(block_ctx: BlockCtx, luma_plan: Rlp) -> ResidualPlanePlan {
    plane_of(
        &rect_planes(block_ctx, luma_plan, None, false, None, false),
        Pl::Y,
    )
    .unwrap()
}

fn pos_blk(x: u32, y: u32, tx_size: u8) -> PositionedLumaCoeffBlock {
    PositionedLumaCoeffBlock {
        x,
        y,
        tx_size,
        middle: false,
        coeffs: empty_coeffs(),
    }
}

fn plain_intra_edge() -> IntraEdgeCtx {
    IntraEdgeCtx {
        enable_ibp: false,
        enable_intra_edge_filter: false,
        above_smooth: false,
        left_smooth: false,
        chroma_above_smooth: false,
        chroma_left_smooth: false,
    }
}

fn write_y(ws: &mut CurrentFrameWorkspace<u8>, x: usize, y: usize, lw: u8, lh: u8, data: &[u8]) {
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        Pl::Y,
        x,
        y,
        IntraRectBlockSize::new(lw, lh).unwrap(),
        data,
    )
    .unwrap();
}

#[test]
fn plans_shapes_bounds_and_invariants() {
    for (w4, h4, bd, plane, exp) in [
        (16, 16, B8, Pl::Y, (6, 6)),
        (16, 16, B10, Pl::U, (5, 5)),
        (16, 16, B8, Pl::V, (5, 5)),
        (16, 8, B8, Pl::Y, (6, 5)),
        (16, 8, B10, Pl::U, (5, 4)),
        (16, 8, B8, Pl::V, (5, 4)),
    ] {
        let ps = dc_planes(bctx(0, 0, w4, h4, bd), Some(dc_uv()), false, false);
        let p = plane_of(&ps, plane).unwrap();
        assert_eq!((p.tx.width_log2(), p.tx.height_log2()), exp);
    }

    let dc_uv_p = dc_planes(bctx(0, 0, 16, 16, B10), Some(dc_uv()), true, false);
    assert!(plane_of(&dc_uv_p, Pl::Y).unwrap().fsc_mode);
    for id in [Pl::U, Pl::V] {
        let p = plane_of(&dc_uv_p, id).unwrap();
        assert_eq!(p.reconstruction, Rrp::Rect { use_tcq: false });
        assert!(!p.fsc_mode && p.txb_skip_fsc_mode);
    }

    let dpcm_plan = Some(Rcp::Mode(Scm::Vertical, Some(DpcmDirection::Vertical)));
    let dpcm_uv = dc_planes(bctx(0, 0, 16, 16, B8), dpcm_plan, false, false);
    for id in [Pl::U, Pl::V] {
        let exp = Rrp::Chroma {
            mode: Scm::Vertical,
            dpcm: Some(DpcmDirection::Vertical),
        };
        assert_eq!(plane_of(&dpcm_uv, id).unwrap().reconstruction, exp);
    }

    let cp_in = ResidualPlanInput::Chroma {
        chroma_plan: Rcp::Mode(Scm::Dc, None),
        lossless_luma_fsc: true,
    };
    let cp = collect_planes(bctx(0, 6, 2, 2, B8), cp_in).unwrap();
    for id in [Pl::U, Pl::V] {
        let p = plane_of(&cp, id).unwrap();
        assert!(
            !p.fsc_mode && !p.txb_skip_fsc_mode && p.reconstruction_tx_type == Some(IDTX as u8)
        );
        let mut coeffs = empty_coeffs();
        p.apply_reconstruction_tx_type(&mut coeffs);
        assert_eq!(coeffs.plane_tx_type(), IDTX);
    }

    let large = dc_planes(bctx(0, 0, 32, 16, B10), None, false, false);
    assert_eq!(large.len(), 2);
    assert!(large.iter().all(|p| {
        (p.tx.width4(), p.tx.height4()) == (16, 16)
            && !p.tx_fills_residual_block()
            && (p.residual_width4, p.residual_height4) == (32, 16)
    }));

    for (&w4, &h4) in NUM_4X4_BLOCKS_WIDE.iter().zip(&NUM_4X4_BLOCKS_HIGH) {
        let (w4, h4) = (w4 as usize, h4 as usize);
        let blk = BlockRect::new(0, 0, w4, h4);
        let tx = TxShape::from_luma_4x4(w4, h4).unwrap();
        for chroma in [
            ChromaFormatIdc::Yuv420,
            ChromaFormatIdc::Yuv422,
            ChromaFormatIdc::Yuv444,
        ] {
            for lossless in [false, true] {
                let c = BlockCtx::new(blk, tx, w4, h4, B8, chroma).with_chroma_ref(blk, tx);
                for p in dc_planes(c, Some(dc_uv()), false, lossless) {
                    let i = usize::from(p.tx_size);
                    assert_eq!(
                        (TX_WIDTH_LOG2[i], TX_HEIGHT_LOG2[i]),
                        (p.tx.width_log2() as i32, p.tx.height_log2() as i32)
                    );
                }
            }
        }
    }
    let make = |w4: usize, h4: usize| {
        let c = ctx_full((0, 0, w4, h4), (w4, h4), B8, ChromaFormatIdc::Yuv444);
        collect_planes(
            c,
            ResidualPlanInput::Rect {
                luma_plan: Rlp::Dc { use_tcq: false },
                chroma_plan: Some(dc_uv()),
                luma_fsc_mode: false,
                luma_lossless_tx_size: None,
                lossless: false,
            },
        )
    };
    assert_eq!(make(64, 64).unwrap().len(), MAX_RESIDUAL_PLANES);
    assert_eq!(make(65, 64), Err(ResidualPlanError::InvalidGeometry));

    let partial = collect_planes(
        BlockCtx::new(
            BlockRect::new(0, 0, 64, 64),
            TxShape::from_luma_4x4(64, 64).unwrap(),
            66,
            34,
            B8,
            ChromaFormatIdc::Yuv420,
        ),
        ResidualPlanInput::Rect {
            luma_plan: Rlp::Dc { use_tcq: false },
            chroma_plan: Some(dc_uv()),
            luma_fsc_mode: false,
            luma_lossless_tx_size: None,
            lossless: false,
        },
    )
    .unwrap();
    let luma: Vec<_> = partial.iter().filter(|p| p.plane_id == Pl::Y).collect();
    assert_eq!(luma.len(), 12);
    assert!(luma.iter().all(|p| p.y < 34 * 4));
    assert_eq!(partial.iter().filter(|p| p.plane_id != Pl::Y).count(), 8);

    for (tx, (&wl, &hl)) in TX_WIDTH_LOG2.iter().zip(&TX_HEIGHT_LOG2).enumerate() {
        assert_eq!(splot_recon::tx_size_index(wl as u32, hl as u32), Ok(tx));
    }
    assert!(splot_recon::tx_size_index(7, 7).is_err() && splot_recon::tx_size_index(8, 8).is_err());
    assert!(
        core::mem::size_of::<ParsedResidualPlane>() <= 120
            && !core::mem::needs_drop::<ParsedResidualPlane>()
            && !core::mem::needs_drop::<ParsedTransformUnit>()
    );
}

#[test]
fn deblock_recorder_and_chroma_ref_and_chunk_ordering() {
    let tx_8x8 = splot_recon::tx_size_index(3, 3).unwrap();
    let (mut blocks, mut chroma_blocks, mut tx_skip_records) = (
        Vec::new(),
        crate::filters::deblock::ChromaDeblockRecords::default(),
        Vec::new(),
    );
    let mut rec = DeblockRecorder {
        needs: FilterRecordNeeds::ALL,
        blocks: &mut blocks,
        chroma_blocks: &mut chroma_blocks,
        tx_skip_records: &mut tx_skip_records,
        block_r: 0,
        block_c: 0,
        chroma_subsampling: (1, 0),
        qindex: 37,
        lossless: true,
    };
    rec.record_chroma_unit(Pl::U, 0, 8, tx_8x8);
    rec.record_chroma_unit(Pl::U, 8, 8, tx_8x8);
    rec.record_chroma_unit(Pl::V, 0, 8, tx_8x8);
    assert_eq!(chroma_blocks.len(), 2);
    let (c0, c1) = (&chroma_blocks[0], &chroma_blocks[1]);
    assert_eq!(
        (c0.c, c1.c, c1.n4w, c1.r, c1.n4h, c0.qindex, c0.lossless),
        (0, 4, 4, 2, 2, 37, true)
    );

    let cfl = Rcp::Cfl {
        params: CflParams::DerivedAlpha,
        cfl_ds_filter_index: 0,
        sb_mib: 16,
    };
    let bc = bctx(0, 0, 32, 16, B10);
    let coords = |ps: &[ResidualPlanePlan]| {
        ps.iter()
            .map(|p| (p.plane_id, p.x, p.y))
            .collect::<Vec<_>>()
    };
    for (chroma, defer) in [(cfl, true), (Rcp::Mode(Scm::Dc, None), false)] {
        let planes = dc_planes(bc, Some(chroma), false, false);
        assert_eq!(
            coords(&planes),
            [(Pl::Y, 0, 0), (Pl::U, 0, 0), (Pl::V, 0, 0), (Pl::Y, 64, 0)]
        );
        assert!(
            planes
                .iter()
                .filter(|p| p.plane_id != Pl::Y)
                .all(|p| p.defer_reconstruction == defer)
        );
        if defer {
            let u = plane_of(&planes, Pl::U).unwrap();
            let tu = u
                .transform_unit_plan(bc.frame(), &pos_blk(u.x, u.y, TX_4X4 as u8))
                .unwrap();
            assert_eq!(tu.reconstruction, u.reconstruction);
        }
    }

    let c444 = ctx_full((0, 0, 64, 64), (64, 64), B10, ChromaFormatIdc::Yuv444);
    let max_444 = dc_planes(c444, Some(cfl), false, false);
    let n_def = max_444.iter().filter(|p| p.defer_reconstruction).count();
    assert_eq!(n_def, plan::MAX_DEFERRED_CHROMA_PLANES);

    let cref1 = bctx(1, 11, 1, 1, B8).with_chroma_ref(
        BlockRect::new(0, 10, 2, 2),
        TxShape::from_luma_4x4(2, 2).unwrap(),
    );
    let ps1 = dc_planes(cref1, Some(Rcp::Mode(Scm::Paeth, None)), false, false);
    let u1 = plane_of(&ps1, Pl::U).unwrap();
    assert_eq!(
        (u1.x, u1.y, u1.tx.width_log2(), u1.tx.height_log2()),
        (20, 0, 2, 2)
    );

    let cref2 = bctx(23, 19, 1, 1, B8).with_chroma_ref(
        BlockRect::new(22, 16, 4, 2),
        TxShape::from_luma_4x4(4, 2).unwrap(),
    );
    let ps2 = rect_planes(
        cref2,
        Rlp::Dc { use_tcq: false },
        Some(dc_uv()),
        true,
        Some(0),
        true,
    );
    let u2 = plane_of(&ps2, Pl::U).unwrap();
    assert_eq!(
        (
            u2.x,
            u2.y,
            u2.tx.width4(),
            u2.tx.height4(),
            u2.txb_skip_fsc_mode
        ),
        (32, 44, 2, 1, true)
    );

    let p444 = dc_planes(
        ctx_full((0, 0, 32, 16), (32, 32), B8, ChromaFormatIdc::Yuv444),
        Some(dc_uv()),
        false,
        false,
    );
    assert_eq!(
        coords(&p444),
        [
            (Pl::Y, 0, 0),
            (Pl::U, 0, 0),
            (Pl::V, 0, 0),
            (Pl::Y, 64, 0),
            (Pl::U, 64, 0),
            (Pl::V, 64, 0)
        ]
    );

    let p_ll = dc_planes(
        bctx(0, 0, 32, 16, B8),
        Some(Rcp::Mode(Scm::D45, None)),
        false,
        true,
    );
    assert_eq!(
        coords(&p_ll),
        [
            (Pl::Y, 0, 0),
            (Pl::U, 0, 0),
            (Pl::V, 0, 0),
            (Pl::Y, 64, 0),
            (Pl::U, 32, 0),
            (Pl::V, 32, 0)
        ]
    );
}

#[test]
fn mrl_directional_and_palette_unit_replanning() {
    let c = ctx_full((32, 0, 16, 32), (64, 64), B10, ChromaFormatIdc::Yuv420);
    let planes = rect_planes(
        c,
        dir_mrl(157, 3, 0, true, false, false),
        None,
        false,
        None,
        false,
    );
    let mrl_state = |p: ResidualPlanePlan| match p.reconstruction {
        Rrp::Luma(Rlp::Directional { mrl: Some(m), .. }) => {
            (p.y, m.above_mrl_index, m.is_sb_boundary)
        }
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(
        (mrl_state(planes[0]), mrl_state(planes[1])),
        ((128, 0, true), (192, 3, false))
    );

    let lc45 = LumaTransformTypeContext::with_mrl_indices(IntraYMode::D45, 2, 2, None);
    for sec in [false, true] {
        let base = dir_mrl(50, 2, 0, true, sec, true);
        assert_eq!(
            y_plane_of(bctx(0, 0, 4, 8, B8), base).unit_directional_replan(lc45),
            Rrp::Luma(dir_mrl(230, 2, 0, true, sec, true))
        );
        assert_eq!(
            y_plane_of(bctx(0, 0, 8, 8, B8), base).unit_directional_replan(lc45),
            Rrp::Luma(dir_mrl(50, 2, 0, true, sec, true))
        );
    }
    let lc203 = LumaTransformTypeContext::with_mrl_indices(IntraYMode::D203, 2, 1, None);
    let p203 = y_plane_of(bctx(0, 0, 8, 4, B8), dir_mrl(210, 1, 0, true, true, false));
    assert_eq!(
        p203.unit_directional_replan(lc203),
        Rrp::Luma(dir_mrl(30, 1, 0, true, true, false))
    );

    let frame = bctx(0, 0, 1, 1, B8).frame();
    let tx16 = splot_recon::tx_size_index(4, 4).unwrap() as u8;
    let mid_unit = y_plane_of(bctx(0, 0, 8, 8, B8), dir_mrl(135, 3, 0, true, true, false))
        .transform_unit_plan(frame, &pos_blk(0, 16, tx16))
        .unwrap();
    let lc135 = LumaTransformTypeContext::with_mrl_indices(IntraYMode::D135, 0, 3, None);
    assert_eq!(
        mid_unit.unit_directional_replan(lc135),
        Rrp::Luma(dir_mrl(135, 3, 3, false, true, false))
    );

    let cd_ctx = bctx(0, 0, 4, 16, B10);
    let cd_chroma = Some(Rcp::Directional {
        mode: Scm::D67,
        angle_delta_uv: 0,
        dpcm: None,
    });
    let cu = plane_of(&dc_planes(cd_ctx, cd_chroma, false, true), Pl::U).unwrap();
    let dc_lc = LumaTransformTypeContext::new(IntraYMode::Dc, 0);
    assert_eq!(
        cu.unit_directional_replan(dc_lc),
        Rrp::ChromaOneSided(247, None)
    );
    let cu_u = cu
        .transform_unit_plan(cd_ctx.frame(), &pos_blk(cu.x, cu.y, TX_4X4 as u8))
        .unwrap();
    assert_eq!(
        cu_u.unit_directional_replan(dc_lc),
        Rrp::ChromaOneSided(67, None)
    );

    let palette = LumaPalette::from_size_symbol(Symbol::new(2), [16, 64, 128, 240, 0, 0, 0, 0]);
    let pp_ctx = bctx(2, 3, 16, 16, B10);
    let plane = y_plane_of(
        pp_ctx,
        Rlp::Palette {
            palette,
            use_tcq: false,
        },
    );
    let (pw, ph) = (
        1usize << plane.tx.width_log2(),
        1usize << plane.tx.height_log2(),
    );
    let parent_map: Vec<u8> = (0..pw * ph).map(|i| (i % 251) as u8).collect();
    let mut maps = vec![255; 16];
    maps.extend_from_slice(&parent_map);
    let parent = core::num::NonZeroU32::new(17);
    for tx_size in 0..TX_WIDTH_LOG2.len() {
        let (lw, lh) = tx_size_log2(tx_size).unwrap();
        let (w, h) = (1usize << lw, 1usize << lh);
        let (lx, ly) = (if w == pw { 0 } else { 4 }, if h == ph { 0 } else { 8 });
        let coeff = pos_blk(plane.x + lx as u32, plane.y + ly as u32, tx_size as u8);
        let unit = plane.transform_unit_plan(pp_ctx.frame(), &coeff).unwrap();
        assert_eq!(unit.reconstruction, plane.reconstruction);
        let off = plane
            .palette_color_map_for_unit(&mut maps, parent, &coeff)
            .unwrap();
        let exp: Vec<u8> = (0..h)
            .flat_map(|r| parent_map[(ly + r) * pw + lx..][..w].iter().copied())
            .collect();
        assert_eq!(unit.palette_color_map(&maps, off).unwrap().unwrap(), exp);
    }
    let (px, py) = (plane.x as usize, plane.y as usize);
    let mut pmap = vec![3; pw * ph];
    for (x, y, exp_ctx) in [
        (px - 1, py, "palette transform X origin"),
        (px, py - 1, "palette transform Y origin"),
        (px + pw, py, "palette transform extent"),
    ] {
        let blk = pos_blk(x as u32, y as u32, 0);
        let r = plane.palette_color_map_for_unit(&mut pmap, core::num::NonZeroU32::new(1), &blk);
        assert!(
            matches!(r, Err(GeneralIntraResidualError::InvalidReconstructionState { context }) if context == exp_ctx)
        );
    }

    let sy = y_plane_of(
        bctx(0, 0, 16, 16, B8),
        Rlp::Smooth {
            mode: IntraSmoothMode::Smooth,
            use_tcq: false,
        },
    );
    assert!(matches!(
        sy.transform_unit_plan(frame, &pos_blk(4, 4, u8::MAX)),
        Err(GeneralIntraResidualError::TransformPartitionGeometry {
            table: "Tx_Width_Log2",
            index: 255
        })
    ));
}

#[test]
fn lossless_u_handoff_publication_clipped_partition_and_tile_top_masking() {
    let u_plane = plane_of(
        &dc_planes(bctx(0, 0, 4, 4, B8), Some(dc_uv()), false, true),
        Pl::U,
    )
    .unwrap();
    let unit = |zero: bool| {
        let mut coeffs = empty_coeffs();
        if !zero {
            (coeffs.eob, coeffs.quant_len) = (1, 16);
        }
        let block = PositionedLumaCoeffBlock {
            x: u_plane.x,
            y: u_plane.y,
            tx_size: u_plane.tx_size,
            middle: false,
            coeffs,
        };
        ParsedTransformUnit {
            block,
            palette_color_map: None,
        }
    };
    let parsed_u = |r| ParsedResidualPlane {
        plane: u_plane,
        kind: ParsedResidualPlaneKind::Lossless(r),
    };
    assert!(!parsed_u(1..3).u_nonzero(&[unit(true), unit(false), unit(true)]));
    assert!(parsed_u(1..3).u_nonzero(&[unit(false), unit(true), unit(false)]));

    let y_plane = y_plane_of(bctx(0, 0, 16, 16, B8), Rlp::Dc { use_tcq: false });
    let mut bd = TileBlockDecodedState::new(3, 1, 1, 32, 32, 32).unwrap();
    bd.clear_superblock(0, 0);
    let later = bctx(16, 0, 16, 16, B8);
    assert_eq!(
        later
            .neighbours_from_block_decoded(Pl::Y, &bd)
            .num_above_right(),
        0
    );
    ResidualPlanePlan {
        x: 64,
        y: 0,
        ..y_plane
    }
    .publish_luma_transform(&mut bd);
    assert_eq!(
        later
            .neighbours_from_block_decoded(Pl::Y, &bd)
            .num_above_right(),
        16
    );

    let bc = ctx_full((8, 8, 16, 16), (16, 16), B8, ChromaFormatIdc::Yuv420);
    let plane = y_plane_of(bc, Rlp::Dc { use_tcq: false });
    let tx32 = splot_recon::tx_size_index(5, 5).unwrap();
    let (mut d_blocks, mut c_blocks, mut skips, mut units) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut deblock = DeblockRecorder {
        needs: FilterRecordNeeds::ALL,
        blocks: &mut d_blocks,
        chroma_blocks: &mut c_blocks,
        tx_skip_records: &mut skips,
        block_r: 8,
        block_c: 8,
        chroma_subsampling: (1, 1),
        qindex: 0,
        lossless: false,
    };
    for (x, y) in [(32, 32), (64, 32), (32, 64), (64, 64)] {
        if x < 64 && y < 64 {
            let b = pos_blk(x, y, tx32 as u8);
            plane
                .retain_luma_unit(b, None, &mut deblock, &mut units, &mut Vec::new())
                .unwrap();
        }
    }
    assert_eq!((units.len(), d_blocks.len(), skips.len()), (1, 1, 1));
    let db = &d_blocks[0];
    assert_eq!(
        (db.r, db.c, db.n4w, db.n4h, usize::from(db.tx)),
        (8, 8, 8, 8, tx32)
    );

    let mut ws = new_general_intra_workspace::<u8>(96, 96, B8, PixelFormat::Yuv420).unwrap();
    write_y(&mut ws, 32, 28, 5, 2, &[192; 128]);
    write_y(&mut ws, 28, 32, 2, 5, &[64; 128]);
    let (mut decoded, mut exp_decoded) = (
        TileBlockDecodedState::new(3, 1, 1, 16, 24, 24).unwrap(),
        TileBlockDecodedState::new(3, 1, 1, 16, 24, 24).unwrap(),
    );
    decoded.clear_superblock(0, 0);
    exp_decoded.clear_superblock(0, 0);
    exp_decoded.set_luma_transform(32, 32, 8, 8);
    let parsed = ParsedResidualPlane {
        plane,
        kind: ParsedResidualPlaneKind::PartitionedLuma(0..1),
    };
    let mut scratch = GeneralIntraReconScratch::default();
    crate::test_support::with_auto_backend!(backend => {
        let mut step = super::reconstruct_dispatch::ReconStep {
            backend, frame: bc.frame(), scratch: &mut scratch, workspace: &mut ws, qindex: 0,
            intra_edge: plain_intra_edge(), luma_context: LumaTransformTypeContext::new(IntraYMode::Dc, 0),
        };
        parsed.reconstruct(&mut step, &mut decoded, &[], &units, &[])
    }).unwrap();
    assert_eq!(decoded, exp_decoded);
    let s = (
        ws.reconstructed_sample(Pl::Y, 32, 32),
        ws.reconstructed_sample(Pl::Y, 63, 63),
        ws.reconstructed_sample(Pl::Y, 64, 32),
    );
    assert_eq!(s, (Ok(128), Ok(128), Ok(0)));

    let tile_top_samples = |luma_plan: Rlp, above: u8| -> Vec<u8> {
        let tc = ctx_full((2, 2, 2, 2), (16, 16), B8, ChromaFormatIdc::Yuv420)
            .with_tile_bounds(2, 0, 16);
        let mut tws = new_general_intra_workspace::<u8>(64, 64, B8, PixelFormat::Yuv420).unwrap();
        write_y(&mut tws, 8, 4, 3, 2, &[above; 32]);
        let left: Vec<u8> = [40u8, 45, 50, 55, 60, 65, 70, 75]
            .into_iter()
            .flat_map(|v| [v; 4])
            .collect();
        write_y(&mut tws, 4, 8, 2, 3, &left);
        let tbd = TileBlockDecodedState::new(3, 1, 1, 16, 16, 16).unwrap();
        let pl = y_plane_of(tc, luma_plan);
        let mut tscratch = GeneralIntraReconScratch::default();
        crate::test_support::with_auto_backend!(backend => {
            let mut step = reconstruct_dispatch::ReconStep {
                backend, frame: tc.frame(), scratch: &mut tscratch, workspace: &mut tws, qindex: 0,
                intra_edge: plain_intra_edge(), luma_context: LumaTransformTypeContext::new(IntraYMode::Dc, 0),
            };
            pl.reconstruct(&mut step, &tbd, empty_coeffs().view(&[]), None)
        }).unwrap();
        (0..8)
            .flat_map(|r| (0..8).map(move |c| (r, c)))
            .map(|(r, c)| tws.reconstructed_sample(Pl::Y, 8 + c, 8 + r).unwrap())
            .collect()
    };
    let sm_v = Rlp::Smooth {
        mode: IntraSmoothMode::SmoothVertical,
        use_tcq: false,
    };
    for plan in [Rlp::Dc { use_tcq: false }, sm_v] {
        assert_eq!(tile_top_samples(plan, 7), tile_top_samples(plan, 240));
    }
}
