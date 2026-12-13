// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{IntraYMode, TileBlockDecodedState};
use crate::tile::block_context::{BlockCtx, BlockRect, TxShape};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::symbol::Symbol;
use splot_core::tables::conversion::{NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, TX_HEIGHT_LOG2};
use splot_recon::{BitDepth, DpcmDirection};

impl GeneralIntraResidualPlan {
    fn plane_plan(&self, plane_id: PlaneId) -> Option<ResidualPlanePlan> {
        self.planes.iter().find(|p| p.plane_id == plane_id).copied()
    }
}

fn ctx_with_chroma(block: BlockRect, bd: BitDepth, chroma: ChromaFormatIdc) -> BlockCtx {
    let tx = TxShape::from_luma_4x4(block.width4(), block.height4()).unwrap();
    BlockCtx::new(block, tx, 32, 32, bd, chroma)
}

fn ctx(block: BlockRect, bd: BitDepth) -> BlockCtx {
    ctx_with_chroma(block, bd, ChromaFormatIdc::Yuv420)
}

fn empty_luma_coeffs() -> crate::bitstream::tile_payload::LumaCoeffBlock {
    crate::bitstream::tile_payload::LumaCoeffBlock::empty(0, false)
}

fn dir_mrl(
    p_angle: u16,
    mrl_index: u8,
    above_mrl_index: u8,
    is_sb_boundary: bool,
    secondary_mrl: bool,
    use_tcq: bool,
) -> RectLumaPlan {
    RectLumaPlan::Directional {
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

fn mrl_plane(w4: usize, h4: usize, luma_plan: RectLumaPlan) -> ResidualPlanePlan {
    GeneralIntraResidualPlan::rect(
        ctx(BlockRect::new(0, 0, w4, h4), BitDepth::Eight),
        luma_plan,
        None,
        false,
        None,
        false,
    )
    .unwrap()
    .plane_plan(PlaneId::Y)
    .unwrap()
}

fn dc_plan(
    block_ctx: BlockCtx,
    chroma: Option<RectChromaPlan>,
    fsc: bool,
    lossless: bool,
) -> GeneralIntraResidualPlan {
    GeneralIntraResidualPlan::rect(
        block_ctx,
        RectLumaPlan::Dc { use_tcq: false },
        chroma,
        fsc,
        None,
        lossless,
    )
    .unwrap()
}

fn plain_intra_edge() -> crate::prediction::intra_edge::IntraEdgeCtx {
    crate::prediction::intra_edge::IntraEdgeCtx {
        enable_ibp: false,
        enable_intra_edge_filter: false,
        above_smooth: false,
        left_smooth: false,
        chroma_above_smooth: false,
        chroma_left_smooth: false,
    }
}

#[test]
fn plans_square_rect_chroma_fsc_and_chunk_invariants() {
    for (rect, bd, plane, exp) in [
        (
            BlockRect::new(0, 0, 16, 16),
            BitDepth::Eight,
            PlaneId::Y,
            (6, 6),
        ),
        (
            BlockRect::new(0, 0, 16, 16),
            BitDepth::Ten,
            PlaneId::U,
            (5, 5),
        ),
        (
            BlockRect::new(0, 0, 16, 16),
            BitDepth::Eight,
            PlaneId::V,
            (5, 5),
        ),
        (
            BlockRect::new(0, 0, 16, 8),
            BitDepth::Eight,
            PlaneId::Y,
            (6, 5),
        ),
        (
            BlockRect::new(0, 0, 16, 8),
            BitDepth::Ten,
            PlaneId::U,
            (5, 4),
        ),
        (
            BlockRect::new(0, 0, 16, 8),
            BitDepth::Eight,
            PlaneId::V,
            (5, 4),
        ),
    ] {
        let p = dc_plan(
            ctx(rect, bd),
            Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
            false,
            false,
        )
        .plane_plan(plane)
        .unwrap();
        assert_eq!((p.tx.width_log2(), p.tx.height_log2()), exp);
    }

    let c = ctx(BlockRect::new(0, 0, 16, 8), BitDepth::Eight);
    let prev = GeneralIntraResidualPlan::chroma(
        c,
        RectChromaPlan::Mode(SupportedChromaMode::Dc, None),
        false,
    )
    .unwrap();
    let luma_only = GeneralIntraResidualPlan::collect(
        Some(prev),
        c,
        ResidualPlanInput::Rect {
            luma_plan: RectLumaPlan::Dc { use_tcq: true },
            chroma_plan: None,
            luma_fsc_mode: false,
            luma_lossless_tx_size: None,
            lossless: false,
        },
    )
    .unwrap();
    assert!(
        luma_only.plane_plan(PlaneId::Y).is_some() && luma_only.plane_plan(PlaneId::U).is_none()
    );

    let dc_uv = dc_plan(
        ctx(BlockRect::new(0, 0, 16, 16), BitDepth::Ten),
        Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
        true,
        false,
    );
    assert!(dc_uv.plane_plan(PlaneId::Y).unwrap().fsc_mode);
    for id in [PlaneId::U, PlaneId::V] {
        let p = dc_uv.plane_plan(id).unwrap();
        assert_eq!(
            p.reconstruction,
            ResidualReconstructionPlan::Rect { use_tcq: false }
        );
        assert!(!p.fsc_mode && p.txb_skip_fsc_mode);
    }

    let dpcm_uv = dc_plan(
        ctx(BlockRect::new(0, 0, 16, 16), BitDepth::Eight),
        Some(RectChromaPlan::Mode(
            SupportedChromaMode::Vertical,
            Some(DpcmDirection::Vertical),
        )),
        false,
        false,
    );
    for id in [PlaneId::U, PlaneId::V] {
        assert_eq!(
            dpcm_uv.plane_plan(id).unwrap().reconstruction,
            ResidualReconstructionPlan::Chroma {
                mode: SupportedChromaMode::Vertical,
                dpcm: Some(DpcmDirection::Vertical),
            }
        );
    }

    let cp = GeneralIntraResidualPlan::chroma(
        ctx(BlockRect::new(0, 6, 2, 2), BitDepth::Eight),
        RectChromaPlan::Mode(SupportedChromaMode::Dc, None),
        true,
    )
    .unwrap();
    for id in [PlaneId::U, PlaneId::V] {
        let p = cp.plane_plan(id).unwrap();
        assert!(
            !p.fsc_mode && !p.txb_skip_fsc_mode && p.reconstruction_tx_type == Some(IDTX as u8)
        );
        let mut coeffs = empty_luma_coeffs();
        p.apply_reconstruction_tx_type(&mut coeffs);
        assert_eq!(coeffs.plane_tx_type(), IDTX);
    }

    let large = dc_plan(
        ctx(BlockRect::new(0, 0, 32, 16), BitDepth::Ten),
        None,
        false,
        false,
    );
    assert_eq!(large.planes.len(), 2);
    assert!(large.planes.iter().all(|p| {
        (p.tx.width4(), p.tx.height4()) == (16, 16)
            && !p.tx_fills_residual_block()
            && (p.residual_width4, p.residual_height4) == (32, 16)
    }));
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
        needs: crate::filters::wienerns_lr::FilterRecordNeeds::ALL,
        blocks: &mut blocks,
        chroma_blocks: &mut chroma_blocks,
        tx_skip_records: &mut tx_skip_records,
        block_r: 0,
        block_c: 0,
        chroma_subsampling: (1, 0),
        qindex: 37,
        lossless: true,
    };
    rec.record_chroma_unit(PlaneId::U, 0, 8, tx_8x8);
    rec.record_chroma_unit(PlaneId::U, 8, 8, tx_8x8);
    rec.record_chroma_unit(PlaneId::V, 0, 8, tx_8x8);
    assert_eq!(chroma_blocks.len(), 2);
    assert_eq!(
        (
            chroma_blocks[0].c,
            chroma_blocks[1].c,
            chroma_blocks[1].n4w,
            chroma_blocks[1].r,
            chroma_blocks[1].n4h,
            chroma_blocks[0].qindex,
            chroma_blocks[0].lossless
        ),
        (0, 4, 4, 2, 2, 37, true)
    );

    let cfl = RectChromaPlan::Cfl {
        params: CflParams::DerivedAlpha,
        cfl_ds_filter_index: 0,
        sb_mib: 16,
    };
    for (chroma, defer) in [
        (cfl, true),
        (RectChromaPlan::Mode(SupportedChromaMode::Dc, None), false),
    ] {
        let plan = dc_plan(
            ctx(BlockRect::new(0, 0, 32, 16), BitDepth::Ten),
            Some(chroma),
            false,
            false,
        );
        assert_eq!(
            plan.planes
                .iter()
                .map(|p| (p.plane_id, p.x, p.y))
                .collect::<Vec<_>>(),
            [
                (PlaneId::Y, 0, 0),
                (PlaneId::U, 0, 0),
                (PlaneId::V, 0, 0),
                (PlaneId::Y, 64, 0)
            ]
        );
        assert!(
            plan.planes
                .iter()
                .filter(|p| p.plane_id != PlaneId::Y)
                .all(|p| p.defer_reconstruction == defer)
        );
        if defer {
            let u = plan.plane_plan(PlaneId::U).unwrap();
            let unit = u
                .transform_unit_plan(
                    plan.frame,
                    &PositionedLumaCoeffBlock {
                        x: u.x,
                        y: u.y,
                        tx_size: TX_4X4 as u8,
                        middle: false,
                        coeffs: empty_luma_coeffs(),
                    },
                )
                .unwrap();
            assert_eq!(unit.reconstruction, u.reconstruction);
        }
    }

    let max_444 = dc_plan(
        BlockCtx::new(
            BlockRect::new(0, 0, 64, 64),
            TxShape::from_luma_4x4(64, 64).unwrap(),
            64,
            64,
            BitDepth::Ten,
            ChromaFormatIdc::Yuv444,
        ),
        Some(cfl),
        false,
        false,
    );
    assert_eq!(
        max_444
            .planes
            .iter()
            .filter(|p| p.defer_reconstruction)
            .count(),
        plan::MAX_DEFERRED_CHROMA_PLANES
    );

    let cref1 = ctx(BlockRect::new(1, 11, 1, 1), BitDepth::Eight).with_chroma_ref(
        BlockRect::new(0, 10, 2, 2),
        TxShape::from_luma_4x4(2, 2).unwrap(),
    );
    let u1 = dc_plan(
        cref1,
        Some(RectChromaPlan::Mode(SupportedChromaMode::Paeth, None)),
        false,
        false,
    )
    .plane_plan(PlaneId::U)
    .unwrap();
    assert_eq!(
        (u1.x, u1.y, u1.tx.width_log2(), u1.tx.height_log2()),
        (20, 0, 2, 2)
    );

    let cref2 = ctx(BlockRect::new(23, 19, 1, 1), BitDepth::Eight).with_chroma_ref(
        BlockRect::new(22, 16, 4, 2),
        TxShape::from_luma_4x4(4, 2).unwrap(),
    );
    let u2 = GeneralIntraResidualPlan::rect(
        cref2,
        RectLumaPlan::Dc { use_tcq: false },
        Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
        true,
        Some(0),
        true,
    )
    .unwrap()
    .plane_plan(PlaneId::U)
    .unwrap();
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

    let p444 = dc_plan(
        ctx_with_chroma(
            BlockRect::new(0, 0, 32, 16),
            BitDepth::Eight,
            ChromaFormatIdc::Yuv444,
        ),
        Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
        false,
        false,
    );
    assert_eq!(
        p444.planes
            .iter()
            .map(|p| (p.plane_id, p.x, p.y))
            .collect::<Vec<_>>(),
        [
            (PlaneId::Y, 0, 0),
            (PlaneId::U, 0, 0),
            (PlaneId::V, 0, 0),
            (PlaneId::Y, 64, 0),
            (PlaneId::U, 64, 0),
            (PlaneId::V, 64, 0)
        ]
    );

    let p_ll = dc_plan(
        ctx(BlockRect::new(0, 0, 32, 16), BitDepth::Eight),
        Some(RectChromaPlan::Mode(SupportedChromaMode::D45, None)),
        false,
        true,
    );
    assert_eq!(
        p_ll.planes
            .iter()
            .map(|p| (p.plane_id, p.x, p.y))
            .collect::<Vec<_>>(),
        [
            (PlaneId::Y, 0, 0),
            (PlaneId::U, 0, 0),
            (PlaneId::V, 0, 0),
            (PlaneId::Y, 64, 0),
            (PlaneId::U, 32, 0),
            (PlaneId::V, 32, 0)
        ]
    );

    let big = BlockRect::new(8, 12, 32, 16);
    let big_tx = TxShape::from_luma_4x4(32, 16).unwrap();
    let p_over = dc_plan(
        BlockCtx::new(
            big,
            big_tx,
            64,
            64,
            BitDepth::Eight,
            ChromaFormatIdc::Yuv444,
        )
        .with_chroma_ref(big, big_tx),
        Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
        false,
        false,
    );
    assert_eq!(
        p_over
            .planes
            .iter()
            .map(|p| (p.plane_id, p.x, p.y, p.tx.width4(), p.tx.height4()))
            .collect::<Vec<_>>(),
        [
            (PlaneId::Y, 48, 32, 16, 16),
            (PlaneId::U, 48, 32, 16, 16),
            (PlaneId::V, 48, 32, 16, 16),
            (PlaneId::Y, 112, 32, 16, 16),
            (PlaneId::U, 112, 32, 16, 16),
            (PlaneId::V, 112, 32, 16, 16)
        ]
    );
    assert!(
        p_over
            .planes
            .iter()
            .filter(|p| p.plane_id != PlaneId::Y)
            .all(|p| !p.tx_fills_residual_block()
                && (p.residual_width4, p.residual_height4) == (32, 16))
    );
}

#[test]
fn av2_block_shapes_bounds_alloc_tx_sizes_and_frame_clipping() {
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
                let c = BlockCtx::new(blk, tx, w4, h4, BitDepth::Eight, chroma)
                    .with_chroma_ref(blk, tx);
                let plan = dc_plan(
                    c,
                    Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
                    false,
                    lossless,
                );
                for p in &plan.planes {
                    assert_eq!(
                        (
                            TX_WIDTH_LOG2[usize::from(p.tx_size)],
                            TX_HEIGHT_LOG2[usize::from(p.tx_size)]
                        ),
                        (p.tx.width_log2() as i32, p.tx.height_log2() as i32)
                    );
                }
            }
        }
    }
    let make = |w4: usize, h4: usize| {
        let c = BlockCtx::new(
            BlockRect::new(0, 0, w4, h4),
            TxShape::from_luma_4x4(w4.min(64), h4.min(64)).unwrap(),
            w4,
            h4,
            BitDepth::Eight,
            ChromaFormatIdc::Yuv444,
        );
        GeneralIntraResidualPlan::rect(
            c,
            RectLumaPlan::Dc { use_tcq: false },
            Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
            false,
            None,
            false,
        )
    };
    assert_eq!(make(64, 64).unwrap().planes.len(), MAX_RESIDUAL_PLANES);
    assert_eq!(make(65, 64), Err(ResidualPlanError::InvalidGeometry));
    assert!(
        GeneralIntraResidualPlan::take(
            None,
            usize::MAX,
            ctx(BlockRect::new(0, 0, 1, 1), BitDepth::Eight).frame()
        )
        .is_err()
    );

    for (tx, (&wl, &hl)) in TX_WIDTH_LOG2.iter().zip(&TX_HEIGHT_LOG2).enumerate() {
        assert_eq!(splot_recon::tx_size_index(wl as u32, hl as u32), Ok(tx));
    }
    assert!(splot_recon::tx_size_index(7, 7).is_err() && splot_recon::tx_size_index(8, 8).is_err());

    let c256 = BlockCtx::new(
        BlockRect::new(0, 0, 64, 64),
        TxShape::from_luma_4x4(64, 64).unwrap(),
        66,
        34,
        BitDepth::Eight,
        ChromaFormatIdc::Yuv420,
    );
    let p256 = dc_plan(
        c256,
        Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
        false,
        false,
    );
    let luma: Vec<_> = p256
        .transform_blocks()
        .filter(|&(pl, ..)| pl == 0)
        .collect();
    assert_eq!(luma.len(), 12);
    assert!(luma.iter().all(|&(_, _, y, ..)| y < 34 * 4));
    assert_eq!(
        p256.transform_blocks().filter(|&(pl, ..)| pl > 0).count(),
        8
    );

    assert!(core::mem::size_of::<ParsedResidualPlane>() <= 120);
    assert!(
        !core::mem::needs_drop::<ParsedResidualPlane>()
            && !core::mem::needs_drop::<ParsedTransformUnit>()
    );
}

#[test]
fn mrl_directional_and_palette_unit_replanning() {
    let b = BlockRect::new(32, 0, 16, 32);
    let c = BlockCtx::new(
        b,
        TxShape::from_luma_4x4(16, 32).unwrap(),
        64,
        64,
        BitDepth::Ten,
        ChromaFormatIdc::Yuv420,
    );
    let plan = GeneralIntraResidualPlan::rect(
        c,
        dir_mrl(157, 3, 0, true, false, false),
        None,
        false,
        None,
        false,
    )
    .unwrap();
    let mrl_state = |p: ResidualPlanePlan| match p.reconstruction {
        ResidualReconstructionPlan::Luma(RectLumaPlan::Directional { mrl: Some(m), .. }) => {
            (p.y, m.above_mrl_index, m.is_sb_boundary)
        }
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(
        (mrl_state(plan.planes[0]), mrl_state(plan.planes[1])),
        ((128, 0, true), (192, 3, false))
    );

    let lc45 = LumaTransformTypeContext::with_mrl_indices(IntraYMode::D45, 2, 2, None);
    for sec in [false, true] {
        let base = dir_mrl(50, 2, 0, true, sec, true);
        assert_eq!(
            mrl_plane(4, 8, base).unit_directional_replan(lc45),
            ResidualReconstructionPlan::Luma(dir_mrl(230, 2, 0, true, sec, true))
        );
        assert_eq!(
            mrl_plane(8, 8, base).unit_directional_replan(lc45),
            ResidualReconstructionPlan::Luma(dir_mrl(50, 2, 0, true, sec, true))
        );
    }

    let left_mrl = mrl_plane(8, 4, dir_mrl(210, 1, 0, true, true, false));
    assert_eq!(
        left_mrl.unit_directional_replan(LumaTransformTypeContext::with_mrl_indices(
            IntraYMode::D203,
            2,
            1,
            None
        )),
        ResidualReconstructionPlan::Luma(dir_mrl(30, 1, 0, true, true, false))
    );

    let mid_unit = mrl_plane(8, 8, dir_mrl(135, 3, 0, true, true, false))
        .transform_unit_plan(
            ctx(BlockRect::new(0, 0, 1, 1), BitDepth::Eight).frame(),
            &PositionedLumaCoeffBlock {
                x: 0,
                y: 16,
                tx_size: splot_recon::tx_size_index(4, 4).unwrap() as u8,
                middle: false,
                coeffs: empty_luma_coeffs(),
            },
        )
        .unwrap();
    assert_eq!(
        mid_unit.unit_directional_replan(LumaTransformTypeContext::with_mrl_indices(
            IntraYMode::D135,
            0,
            3,
            None
        )),
        ResidualReconstructionPlan::Luma(dir_mrl(135, 3, 3, false, true, false))
    );

    let cd = dc_plan(
        ctx(BlockRect::new(0, 0, 4, 16), BitDepth::Ten),
        Some(RectChromaPlan::Directional {
            mode: SupportedChromaMode::D67,
            angle_delta_uv: 0,
            dpcm: None,
        }),
        false,
        true,
    );
    let cu = cd.plane_plan(PlaneId::U).unwrap();
    let dc_lc = LumaTransformTypeContext::new(IntraYMode::Dc, 0);
    assert_eq!(
        cu.unit_directional_replan(dc_lc),
        ResidualReconstructionPlan::ChromaOneSided(247, None)
    );
    let cu4 = cu
        .transform_unit_plan(
            cd.frame,
            &PositionedLumaCoeffBlock {
                x: cu.x,
                y: cu.y,
                tx_size: TX_4X4 as u8,
                middle: false,
                coeffs: empty_luma_coeffs(),
            },
        )
        .unwrap();
    assert_eq!(
        cu4.unit_directional_replan(dc_lc),
        ResidualReconstructionPlan::ChromaOneSided(67, None)
    );

    let palette = LumaPalette::from_size_symbol(Symbol::new(2), [16, 64, 128, 240, 0, 0, 0, 0]);
    let pp = GeneralIntraResidualPlan::rect(
        ctx(BlockRect::new(2, 3, 16, 16), BitDepth::Ten),
        RectLumaPlan::Palette {
            palette,
            use_tcq: false,
        },
        None,
        false,
        None,
        false,
    )
    .unwrap();
    let plane = pp.plane_plan(PlaneId::Y).unwrap();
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
        let coeff = PositionedLumaCoeffBlock {
            x: plane.x + lx as u32,
            y: plane.y + ly as u32,
            tx_size: tx_size as u8,
            middle: false,
            coeffs: empty_luma_coeffs(),
        };
        let unit = plane.transform_unit_plan(pp.frame, &coeff).unwrap();
        assert_eq!(unit.reconstruction, plane.reconstruction);
        let off = plane
            .palette_color_map_for_unit(&mut maps, parent, &coeff)
            .unwrap();
        let exp: Vec<u8> = (0..h)
            .flat_map(|r| {
                parent_map[(ly + r) * pw + lx..(ly + r) * pw + lx + w]
                    .iter()
                    .copied()
            })
            .collect();
        assert_eq!(unit.palette_color_map(&maps, off).unwrap().unwrap(), exp);
    }
    let (px, py) = (plane.x as usize, plane.y as usize);
    let mut pmap = vec![3; pw * ph];
    for (x, y, expected_ctx) in [
        (px - 1, py, "palette transform X origin"),
        (px, py - 1, "palette transform Y origin"),
        (px + pw, py, "palette transform extent"),
    ] {
        let blk = PositionedLumaCoeffBlock {
            x: x as u32,
            y: y as u32,
            tx_size: 0,
            middle: false,
            coeffs: empty_luma_coeffs(),
        };
        assert!(
            matches!(plane.palette_color_map_for_unit(&mut pmap, core::num::NonZeroU32::new(1), &blk), Err(GeneralIntraResidualError::InvalidReconstructionState { context }) if context == expected_ctx)
        );
    }

    let sp = GeneralIntraResidualPlan::rect(
        ctx(BlockRect::new(0, 0, 16, 16), BitDepth::Eight),
        RectLumaPlan::Smooth {
            mode: IntraSmoothMode::Smooth,
            use_tcq: false,
        },
        None,
        false,
        None,
        false,
    )
    .unwrap();
    let sy = sp.plane_plan(PlaneId::Y).unwrap();
    assert_eq!(
        sy.transform_unit_plan(
            sp.frame,
            &PositionedLumaCoeffBlock {
                x: 0,
                y: 0,
                tx_size: TX_4X4 as u8,
                middle: false,
                coeffs: empty_luma_coeffs()
            }
        )
        .unwrap()
        .reconstruction,
        sy.reconstruction
    );
    assert!(matches!(
        sy.transform_unit_plan(
            sp.frame,
            &PositionedLumaCoeffBlock {
                x: 4,
                y: 4,
                tx_size: u8::MAX,
                middle: false,
                coeffs: empty_luma_coeffs()
            }
        ),
        Err(GeneralIntraResidualError::TransformPartitionGeometry {
            table: "Tx_Width_Log2",
            index: 255
        })
    ));
}

#[test]
fn lossless_u_handoff_publication_clipped_partition_and_tile_top_masking() {
    let u_plane = dc_plan(
        ctx(BlockRect::new(0, 0, 4, 4), BitDepth::Eight),
        Some(RectChromaPlan::Mode(SupportedChromaMode::Dc, None)),
        false,
        true,
    )
    .plane_plan(PlaneId::U)
    .unwrap();
    let unit = |zero: bool| {
        let mut coeffs = empty_luma_coeffs();
        if !zero {
            (coeffs.eob, coeffs.quant_len) = (1, 16);
        }
        ParsedTransformUnit {
            block: PositionedLumaCoeffBlock {
                x: u_plane.x,
                y: u_plane.y,
                tx_size: u_plane.tx_size,
                middle: false,
                coeffs,
            },
            palette_color_map: None,
        }
    };
    let parsed_u = |r| ParsedResidualPlane {
        plane: u_plane,
        kind: ParsedResidualPlaneKind::Lossless(r),
    };
    assert!(!parsed_u(1..3).u_nonzero(&[unit(true), unit(false), unit(true)]));
    assert!(parsed_u(1..3).u_nonzero(&[unit(false), unit(true), unit(false)]));

    let y_plane = dc_plan(
        ctx(BlockRect::new(0, 0, 16, 16), BitDepth::Eight),
        None,
        false,
        false,
    )
    .plane_plan(PlaneId::Y)
    .unwrap();
    let mut bd = TileBlockDecodedState::new(3, 1, 1, 32, 32, 32).unwrap();
    bd.clear_superblock(0, 0);
    let later = ctx(BlockRect::new(16, 0, 16, 16), BitDepth::Eight);
    assert_eq!(
        later
            .neighbours_from_block_decoded(PlaneId::Y, &bd)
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
            .neighbours_from_block_decoded(PlaneId::Y, &bd)
            .num_above_right(),
        16
    );

    let blk = BlockRect::new(8, 8, 16, 16);
    let bctx = BlockCtx::new(
        blk,
        TxShape::from_luma_4x4(16, 16).unwrap(),
        16,
        16,
        BitDepth::Eight,
        ChromaFormatIdc::Yuv420,
    );
    let plane = dc_plan(bctx, None, false, false)
        .plane_plan(PlaneId::Y)
        .unwrap();
    let tx32 = splot_recon::tx_size_index(5, 5).unwrap();
    let (mut d_blocks, mut c_blocks, mut skips, mut units) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut deblock = DeblockRecorder {
        needs: crate::filters::wienerns_lr::FilterRecordNeeds::ALL,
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
            plane
                .retain_luma_unit(
                    PositionedLumaCoeffBlock {
                        x,
                        y,
                        tx_size: tx32 as u8,
                        middle: false,
                        coeffs: empty_luma_coeffs(),
                    },
                    None,
                    &mut deblock,
                    &mut units,
                    &mut Vec::new(),
                )
                .unwrap();
        }
    }
    assert_eq!((units.len(), d_blocks.len(), skips.len()), (1, 1, 1));
    assert_eq!(
        (
            d_blocks[0].r,
            d_blocks[0].c,
            d_blocks[0].n4w,
            d_blocks[0].n4h,
            usize::from(d_blocks[0].tx)
        ),
        (8, 8, 8, 8, tx32)
    );

    let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
        96,
        96,
        BitDepth::Eight,
        splot_recon::PixelFormat::Yuv420,
    )
    .unwrap();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        32,
        28,
        splot_recon::IntraRectBlockSize::new(5, 2).unwrap(),
        &[192; 128],
    )
    .unwrap();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        28,
        32,
        splot_recon::IntraRectBlockSize::new(2, 5).unwrap(),
        &[64; 128],
    )
    .unwrap();
    let mut decoded = TileBlockDecodedState::new(3, 1, 1, 16, 24, 24).unwrap();
    decoded.clear_superblock(0, 0);
    let mut exp_decoded = TileBlockDecodedState::new(3, 1, 1, 16, 24, 24).unwrap();
    exp_decoded.clear_superblock(0, 0);
    exp_decoded.set_luma_transform(32, 32, 8, 8);
    let parsed = ParsedResidualPlane {
        plane,
        kind: ParsedResidualPlaneKind::PartitionedLuma(0..1),
    };
    let mut scratch = crate::pipeline::general_intra::GeneralIntraReconScratch::default();
    crate::test_support::with_auto_backend!(backend => {
        let mut step = super::reconstruct_dispatch::ReconStep {
            backend,
            frame: bctx.frame(),
            scratch: &mut scratch,
            workspace: &mut ws,
            qindex: 0,
            intra_edge: plain_intra_edge(),
            luma_context: LumaTransformTypeContext::new(IntraYMode::Dc, 0),
        };
        parsed.reconstruct(&mut step, &mut decoded, &[], &units, &[])
    })
    .unwrap();
    assert_eq!(decoded, exp_decoded);
    assert_eq!(
        (
            ws.reconstructed_sample(PlaneId::Y, 32, 32),
            ws.reconstructed_sample(PlaneId::Y, 63, 63),
            ws.reconstructed_sample(PlaneId::Y, 64, 32)
        ),
        (Ok(128), Ok(128), Ok(0))
    );

    let tile_top_samples = |plan: RectLumaPlan, above: u8| -> Vec<u8> {
        let tc = BlockCtx::new(
            BlockRect::new(2, 2, 2, 2),
            TxShape::from_luma_4x4(2, 2).unwrap(),
            16,
            16,
            BitDepth::Eight,
            ChromaFormatIdc::Yuv420,
        )
        .with_tile_bounds(2, 0, 16);
        let mut tws = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
            64,
            64,
            BitDepth::Eight,
            splot_recon::PixelFormat::Yuv420,
        )
        .unwrap();
        tws.write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            8,
            4,
            splot_recon::IntraRectBlockSize::new(3, 2).unwrap(),
            &[above; 32],
        )
        .unwrap();
        let left: Vec<u8> = [40u8, 45, 50, 55, 60, 65, 70, 75]
            .into_iter()
            .flat_map(|s| [s; 4])
            .collect();
        tws.write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            4,
            8,
            splot_recon::IntraRectBlockSize::new(2, 3).unwrap(),
            &left,
        )
        .unwrap();
        let tbd = TileBlockDecodedState::new(3, 1, 1, 16, 16, 16).unwrap();
        let pl = GeneralIntraResidualPlan::rect(tc, plan, None, false, None, false)
            .unwrap()
            .plane_plan(PlaneId::Y)
            .unwrap();
        let mut tscratch = crate::pipeline::general_intra::GeneralIntraReconScratch::default();
        crate::test_support::with_auto_backend!(backend => {
            let mut step = reconstruct_dispatch::ReconStep {
                backend,
                frame: tc.frame(),
                scratch: &mut tscratch,
                workspace: &mut tws,
                qindex: 0,
                intra_edge: plain_intra_edge(),
                luma_context: LumaTransformTypeContext::new(IntraYMode::Dc, 0),
            };
            pl.reconstruct(&mut step, &tbd, empty_luma_coeffs().view(&[]), None)
        })
        .unwrap();
        (0..8)
            .flat_map(|r| (0..8).map(move |c| (r, c)))
            .map(|(r, c)| tws.reconstructed_sample(PlaneId::Y, 8 + c, 8 + r).unwrap())
            .collect()
    };
    for plan in [
        RectLumaPlan::Dc { use_tcq: false },
        RectLumaPlan::Smooth {
            mode: IntraSmoothMode::SmoothVertical,
            use_tcq: false,
        },
    ] {
        assert_eq!(tile_top_samples(plan, 7), tile_top_samples(plan, 240));
    }
}
