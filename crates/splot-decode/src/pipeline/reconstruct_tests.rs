// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for general intra block reconstruction ([`super`]).

use super::*;
use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, IntraYMode, LumaTransformTypeContext,
    SupportedChromaMode, TransformTool,
};
use crate::test_support::test_backend;
use splot_recon::{IntraCardinalDirection, PixelFormat};

macro_rules! t_items {
    ($($i:item)*) => { $($i)* };
}

t_items! {
fn zero_block() -> LumaCoeffBlock { LumaCoeffBlock::empty(0, false) }
fn target_8(plane: PlaneId, pos: (usize, usize), log2: (u32, u32)) -> BlockTarget {
    BlockTarget::from_log2(plane, pos, log2, 0, BitDepth::Eight).unwrap()
}
fn make_ws(w: usize, h: usize, sample: impl Fn(usize, usize) -> u8) -> CurrentFrameWorkspace<u8> {
    let mut ws = new_general_intra_workspace::<u8>(w, h, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    for r in 0..h { for c in 0..w { ws.set_reconstructed_sample(PlaneId::Y, c, r, sample(c, r)).unwrap(); } }
    ws
}
fn seeded_ws(w: usize, h: usize) -> CurrentFrameWorkspace<u8> {
    make_ws(w, h, |c, r| ((c.min(w.saturating_sub(2)) + r * 3) % 200 + 20) as u8)
}

#[test]
fn inter_sec_tx_secondary_mrl_and_fail_atomic_edge_errors() {
    let mut quant = [0; 32 * 16];
    (quant[0], quant[33], quant[64], quant[96]) = (1, 1, 1, 2);
    let block = LumaCoeffBlock {
        eob: 7, quant_len: quant.len() as u16,
        tool: TransformTool::Ist(crate::bitstream::tile_payload::IntraIstSyntax { sec_tx_type: 3, most_probable_stx_set: None }),
        ..LumaCoeffBlock::new(0, false, true, false, TransformTool::None)
    };
    let run = |b: CoeffBlock<'_>| {
        let mut ws = make_ws(64, 16, |_, _| 42);
        let mut residual = ResidualWorkspace::default();
        let target = BlockTarget { qindex: 215, use_tcq: true, use_ddt: true, ..target_8(PlaneId::Y, (0, 0), (6, 4)) };
        crate::test_support::with_auto_backend!(be => add_residual_if_nonzero(be, &mut ws, &mut residual, b, target))
            .map(|()| ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap())
    };
    assert_eq!(run(block.view(&quant)).unwrap(), 40);
    let mut missing = block;
    missing.tool = TransformTool::None;
    assert_ne!(run(missing.view(&quant)).unwrap(), 40);

    let (mut sc, blk, b) = (GeneralIntraReconScratch::default(), zero_block(), test_backend());
    for (pos, (lw, lh), blend, exp) in [((0, 0), (2, 2), false, 76), ((0, 0), (2, 3), true, 113), ((0, 0), (3, 2), true, 113), ((12, 12), (3, 3), true, 113)] {
        let (mut ws, tg) = (make_ws(16, 16, |_, _| 5), target_8(PlaneId::Y, pos, (lw, lh)));
        let (w, h) = (tg.size.width(), tg.size.height());
        if blend { super::resize_intra_scratch(&mut sc.intra_prediction, PlaneId::Y, tg.size.sample_count()).unwrap().fill(150); }
        crate::test_support::with_auto_backend!(be => super::commit_mrl_luma_block(be, &mut ws, &mut sc, blk.view(&[]), tg, blend, |out, st| { (0..h).for_each(|r| out[r * st..r * st + w].fill(76)); Ok(()) })).unwrap();
        assert!((0..16).all(|r| (0..16).all(|c| ws.reconstructed_sample(PlaneId::Y, c, r).unwrap() == if (pos.0..pos.0 + w).contains(&c) && (pos.1..pos.1 + h).contains(&r) { exp } else { 5 })));
    }
    let mut ws = make_ws(16, 16, |_, _| 37);
    let (before_y, before_u) = (ws.samples(PlaneId::Y).unwrap().to_vec(), ws.samples(PlaneId::U).unwrap().to_vec());
    let is_edge_err = |r: core::result::Result<(), GeneralIntraResidualError>| matches!(r.map_err(GeneralIntraResidualError::into_kind), Err(crate::bitstream::tile_payload::GeneralIntraResidualErrorKind::InvalidDirectionalEdgeState));
    for (p, pos, ang, above, mrl, av) in [
        (PlaneId::Y, (4, 0), 45, true, OneSidedMrl::default(), IntraEdgeAvailability::new(true, false)),
        (PlaneId::Y, (0, 4), 203, false, OneSidedMrl::default(), IntraEdgeAvailability::new(false, true)),
        (PlaneId::U, (4, 4), 45, true, OneSidedMrl { mrl_index: 1, above_mrl_index: 1, secondary_mrl: false }, IntraEdgeAvailability::new(true, true)),
    ] {
        assert!(is_edge_err(reconstruct_one_sided_block(b, &mut ws, &mut sc, blk.view(&[]), target_8(p, pos, (2, 2)), ang, above, 0, mrl, av, OneSidedEdgeFilter::default())));
    }
    let both = IntraEdgeAvailability::new(true, true);
    assert!(is_edge_err(reconstruct_middle_block(b, &mut ws, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (0, 4), (2, 2)), 135, both, TwoSidedMiddleEdgeFilters::default())));
    assert!(is_edge_err(reconstruct_luma_dip_block(b, &mut ws, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (0, 4), (2, 2)), 0, false, (0, 0), both)));
    assert_eq!(ws.samples(PlaneId::Y).unwrap(), before_y);
    assert_eq!(ws.samples(PlaneId::U).unwrap(), before_u);
}

#[test]
fn fallbacks_ibp_cardinal_mrl_right_edge_and_all_modes() {
    let (b, blk, mut sc) = (test_backend(), zero_block(), GeneralIntraReconScratch::default());
    let (none, both) = (IntraEdgeAvailability::new(false, false), IntraEdgeAvailability::new(true, true));
    for (ang, above, exp) in [(45, true, 127u8), (203, false, 129)] {
        let mut ws = make_ws(16, 16, |_, _| 0);
        reconstruct_one_sided_block(b, &mut ws, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (0, 0), (2, 2)), ang, above, 0, OneSidedMrl::default(), none, OneSidedEdgeFilter::default()).unwrap();
        assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), exp);
        if ang == 45 {
            assert!((0..4).all(|r| (0..4).all(|c| ws.reconstructed_sample(PlaneId::Y, c, r).unwrap() == 127)));
        }
    }

    let mut ws = make_ws(16, 16, |_, _| 0);
    reconstruct_general_intra_chroma_block_into(b, &mut ws, &mut sc, blk.view(&[]), target_8(PlaneId::U, (0, 0), (2, 2)), SupportedChromaMode::D45Follow, (0, 0), false, none).unwrap();
    assert!((0..4).all(|r| (0..4).all(|c| ws.reconstructed_sample(PlaneId::U, c, r).unwrap() == 127)));

    let mut ws2 = seeded_ws(16, 16);
    reconstruct_one_sided_block(b, &mut ws2, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (4, 4), (2, 2)), 203, false, 1, OneSidedMrl::default(), both, OneSidedEdgeFilter::default()).unwrap();
    assert_ne!(ws2.reconstructed_sample(PlaneId::Y, 4, 4).unwrap(), 0);

    let mut ws_ibp = make_ws(16, 16, |_, _| 0);
    let ibp = IbpSecondary { second_angle: 225, edge_filter: OneSidedEdgeFilter::default(), num4_far: 0 };
    for pos in [(0, 0), (12, 12)] {
        reconstruct_one_sided_ibp_luma_block(b, &mut ws_ibp, &mut sc, blk.view(&[]), target_8(PlaneId::Y, pos, (3, 3)), 45, 0, OneSidedEdgeFilter::default(), ibp, none).unwrap();
        assert!((pos.1..(pos.1 + 8).min(16)).all(|r| (pos.0..(pos.0 + 8).min(16)).all(|c| (127..=129).contains(&ws_ibp.reconstructed_sample(PlaneId::Y, c, r).unwrap()))));
    }

    let mut ws_h = seeded_ws(64, 64);
    reconstruct_cardinal_block(b, &mut ws_h, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (32, 0), (5, 6)), IntraCardinalDirection::Horizontal, IntraEdgeAvailability::new(false, true)).unwrap();
    for r in 0..64 {
        let left = ws_h.reconstructed_sample(PlaneId::Y, 31, r).unwrap();
        assert_eq!((ws_h.reconstructed_sample(PlaneId::Y, 32, r).unwrap(), ws_h.reconstructed_sample(PlaneId::Y, 63, r).unwrap()), (left, left));
    }

    let mut ws_nl = seeded_ws(64, 64);
    let corner = ws_nl.reconstructed_sample(PlaneId::Y, 0, 3).unwrap();
    reconstruct_cardinal_block(b, &mut ws_nl, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (0, 4), (5, 5)), IntraCardinalDirection::Horizontal, IntraEdgeAvailability::new(true, false)).unwrap();
    assert_eq!(ws_nl.reconstructed_sample(PlaneId::Y, 15, 20).unwrap(), corner);

    for ((dir, pos), secondary_mrl) in [(IntraCardinalDirection::Horizontal, (16, 20)), (IntraCardinalDirection::Vertical, (20, 16))].into_iter().flat_map(|x| [false, true].map(|s| (x, s))) {
        let mut ws_mrl = seeded_ws(48, 48);
        let t = target_8(PlaneId::Y, pos, (5, 5)).with_luma(false, Some(LumaTransformTypeContext::new(IntraYMode::Vertical, 0)));
        reconstruct_cardinal_mrl_luma_block(b, &mut ws_mrl, &mut sc, blk.view(&[]), t, dir, OneSidedMrl { mrl_index: 3, above_mrl_index: 3, secondary_mrl }, both).unwrap();
    }

    for (mrl, sec) in [(None, false), (Some(3), false), (Some(3), true)] {
        for have_left in [true, false] {
            let outs: Vec<Vec<u8>> = [270, 272].into_iter().map(|fw| {
                let mut ws = make_ws(fw, 32, |c, r| ((c.min(269) + r * 3) % 200 + 20) as u8);
                let av = IntraEdgeAvailability::new(true, have_left);
                if let Some(m) = mrl {
                    reconstruct_middle_luma_mrl_block(b, &mut ws, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (264, 16), (3, 3)), 113, OneSidedMrl { mrl_index: m, above_mrl_index: m, secondary_mrl: sec }, false, av).unwrap();
                } else {
                    reconstruct_middle_block(b, &mut ws, &mut sc, blk.view(&[]), target_8(PlaneId::Y, (264, 16), (3, 3)), 113, av, TwoSidedMiddleEdgeFilters::default()).unwrap();
                }
                (16..24).flat_map(|r| (264..270).map(move |c| (c, r))).map(|(c, r)| ws.reconstructed_sample(PlaneId::Y, c, r).unwrap()).collect()
            }).collect();
            assert_eq!(outs[0], outs[1]);
        }
    }

    let (mut ws, t) = (seeded_ws(32, 32), target_8(PlaneId::Y, (8, 8), (3, 3)));
    reconstruct_dc_block(b, &mut ws, &mut sc, blk.view(&[]), t, true, both).unwrap();
    for m in [splot_recon::IntraSmoothMode::Smooth, splot_recon::IntraSmoothMode::SmoothVertical, splot_recon::IntraSmoothMode::SmoothHorizontal] {
        reconstruct_smooth_block(b, &mut ws, &mut sc, blk.view(&[]), t, m, (1, 1), both).unwrap();
    }
    reconstruct_paeth_block(b, &mut ws, &mut sc, blk.view(&[]), t, both).unwrap();
    reconstruct_luma_dip_block(b, &mut ws, &mut sc, blk.view(&[]), t, 0, false, (1, 1), both).unwrap();
    for mode in [
        SupportedChromaMode::Dc, SupportedChromaMode::Smooth, SupportedChromaMode::SmoothVertical, SupportedChromaMode::SmoothHorizontal,
        SupportedChromaMode::Paeth, SupportedChromaMode::D113, SupportedChromaMode::D135, SupportedChromaMode::D157,
        SupportedChromaMode::Vertical, SupportedChromaMode::Horizontal, SupportedChromaMode::D45, SupportedChromaMode::D67, SupportedChromaMode::D203,
    ] {
        reconstruct_general_intra_chroma_block_into(b, &mut ws, &mut sc, blk.view(&[]), target_8(PlaneId::U, (4, 4), (2, 2)), mode, (1, 1), false, both).unwrap();
    }
}
}
