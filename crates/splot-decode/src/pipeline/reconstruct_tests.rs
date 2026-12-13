// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for general intra block reconstruction ([`super`]).

use super::*;
use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, IntraYMode, LumaTransformTypeContext,
    SupportedChromaMode,
};
use crate::test_support::test_backend;
use splot_recon::CurrentFrameSurface;

fn zero_block() -> LumaCoeffBlock {
    LumaCoeffBlock {
        eob: 0,
        scan_order: false,
        #[cfg(feature = "block-evidence")]
        coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
        quant_start: 0,
        quant_len: 0,
        zero_tail: 0,
        intra_ist: None,
        cctx_type: None,
        plane_tx_type: 0,
        use_tcq: false,
        lossless: false,
    }
}

fn target_8(plane_id: PlaneId, (x, y): (usize, usize), (lw, lh): (u32, u32)) -> IntraTarget {
    IntraTarget::from_log2(plane_id, (x, y), (lw, lh), 0, BitDepth::Eight).unwrap()
}

fn filled_ws(w: usize, h: usize, val: u8) -> CurrentFrameWorkspace<u8> {
    let mut ws =
        new_general_intra_workspace::<u8>(w, h, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    for r in 0..h {
        for c in 0..w {
            ws.set_reconstructed_sample(PlaneId::Y, c, r, val).unwrap();
        }
    }
    ws
}

fn seeded_ws(w: usize, h: usize) -> CurrentFrameWorkspace<u8> {
    let mut ws =
        new_general_intra_workspace::<u8>(w, h, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    for r in 0..h {
        for c in 0..w {
            ws.set_reconstructed_sample(
                PlaneId::Y,
                c,
                r,
                ((c.min(w.saturating_sub(2)) + r * 3) % 200 + 20) as u8,
            )
            .unwrap();
        }
    }
    ws
}

#[test]
fn inter_secondary_transform_applies_parsed_sec_tx_type() {
    let mut quant = [0; 32 * 16];
    (quant[0], quant[33], quant[64], quant[96]) = (1, 1, 1, 2);
    let block = LumaCoeffBlock {
        eob: 7,
        quant_len: quant.len() as u16,
        intra_ist: Some(crate::bitstream::tile_payload::IntraIstSyntax {
            sec_tx_type: 3,
            most_probable_stx_set: None,
        }),
        use_tcq: true,
        ..zero_block()
    };
    let run = |b: CoeffBlock<'_>| {
        let mut ws = filled_ws(64, 16, 42);
        reconstruct_inter_block_residual_rect_into(
            &mut CurrentFrameSurface::Frame(&mut ws),
            b,
            PlaneId::Y,
            0,
            0,
            6,
            4,
            215,
            true,
            true,
        )
        .map(|()| ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap())
    };
    assert_eq!(run(block.view(&quant)).unwrap(), 40);
    let mut missing = block;
    missing.intra_ist = None;
    assert_ne!(run(missing.view(&quant)).unwrap(), 40);
}

#[test]
fn secondary_mrl_blends_only_prediction_units_larger_than_4x4() {
    for (lw, lh, expected, calls) in [(2, 2, 76, 1), (2, 3, 113, 2), (3, 2, 113, 2)] {
        let mut ws = filled_ws(16, 16, 0);
        let size = IntraRectBlockSize::new(lw, lh).unwrap();
        let mut actual_calls = 0;
        let pred = crate::test_support::with_auto_backend!(backend => {
            super::sink::build_mrl_luma_prediction(backend, &mut ws, size, true, |_, sec, out| {
                actual_calls += 1;
                out.fill(if sec { 150 } else { 76 });
                Ok(())
            })
        })
        .unwrap();
        assert_eq!(actual_calls, calls);
        assert!(pred.iter().all(|&s| s == expected));
    }
}

#[test]
fn invalid_directional_and_dip_edge_states_are_fail_atomic() {
    let mut ws = filled_ws(16, 16, 37);
    let before_y = ws.samples(PlaneId::Y).unwrap().to_vec();
    let blk = zero_block();
    let err = |r: core::result::Result<(), GeneralIntraResidualError>| {
        matches!(
            r,
            Err(GeneralIntraResidualError::InvalidDirectionalEdgeState)
        )
    };
    assert!(err(reconstruct_one_sided_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (4, 0), (2, 2)),
        45,
        true,
        0,
        OneSidedMrl::default(),
        IntraEdgeAvailability::new(true, false),
        OneSidedEdgeFilter::default(),
    )));
    assert!(err(reconstruct_one_sided_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 4), (2, 2)),
        203,
        false,
        0,
        OneSidedMrl::default(),
        IntraEdgeAvailability::new(false, true),
        OneSidedEdgeFilter::default(),
    )));
    assert!(err(reconstruct_middle_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 4), (2, 2)),
        135,
        IntraEdgeAvailability::new(true, true),
        TwoSidedMiddleEdgeFilters::default(),
    )));
    assert!(err(reconstruct_luma_dip_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 4), (2, 2)),
        0,
        false,
        (0, 0),
        IntraEdgeAvailability::new(true, true),
    )));
    assert_eq!(ws.samples(PlaneId::Y).unwrap(), before_y);
    let before_u = ws.samples(PlaneId::U).unwrap().to_vec();
    assert!(err(reconstruct_one_sided_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::U, (4, 4), (2, 2)),
        45,
        true,
        0,
        OneSidedMrl {
            mrl_index: 1,
            above_mrl_index: 1,
            secondary_mrl: false,
        },
        IntraEdgeAvailability::new(true, true),
        OneSidedEdgeFilter::default(),
    )));
    assert_eq!(ws.samples(PlaneId::U).unwrap(), before_u);
}

#[test]
fn zone1_d45_top_left_synthesizes_no_neighbour_above_fallback() {
    let mut ws = filled_ws(16, 16, 0);
    let blk = zero_block();
    reconstruct_one_sided_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 0), (2, 2)),
        45,
        true,
        0,
        OneSidedMrl::default(),
        IntraEdgeAvailability::new(false, false),
        OneSidedEdgeFilter::default(),
    )
    .unwrap();
    for r in 0..4 {
        for c in 0..4 {
            assert_eq!(ws.reconstructed_sample(PlaneId::Y, c, r).unwrap(), 127);
        }
    }
}

#[test]
fn d45_follow_chroma_top_left_uses_no_neighbour_above_fallback() {
    let mut ws = filled_ws(16, 16, 0);
    let blk = zero_block();
    reconstruct_general_intra_chroma_block_into(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        IntraTarget::from_log2(PlaneId::U, (0, 0), (2, 2), 0, BitDepth::Eight).unwrap(),
        SupportedChromaMode::D45Follow,
        (0, 0),
        false,
        IntraEdgeAvailability::new(false, false),
    )
    .unwrap();
    for r in 0..4 {
        for c in 0..4 {
            assert_eq!(ws.reconstructed_sample(PlaneId::U, c, r).unwrap(), 127);
        }
    }
}

#[test]
fn zone3_d203_top_left_and_interior_leaf_follow_spec_edges() {
    let blk = zero_block();
    let mut ws = filled_ws(16, 16, 0);
    reconstruct_one_sided_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 0), (2, 2)),
        203,
        false,
        0,
        OneSidedMrl::default(),
        IntraEdgeAvailability::new(false, false),
        OneSidedEdgeFilter::default(),
    )
    .unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), 129);

    let mut ws2 = seeded_ws(16, 16);
    reconstruct_one_sided_block(
        test_backend(),
        &mut ws2,
        blk.view(&[]),
        target_8(PlaneId::Y, (4, 4), (2, 2)),
        203,
        false,
        1,
        OneSidedMrl::default(),
        IntraEdgeAvailability::new(true, true),
        OneSidedEdgeFilter::default(),
    )
    .unwrap();
    assert_ne!(ws2.reconstructed_sample(PlaneId::Y, 4, 4).unwrap(), 0);
}

#[test]
fn one_sided_ibp_p45_synthesizes_both_missing_edges() {
    let mut ws = filled_ws(16, 16, 0);
    let blk = zero_block();
    reconstruct_one_sided_ibp_luma_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 0), (3, 3)),
        45,
        0,
        OneSidedEdgeFilter::default(),
        IbpSecondary {
            second_angle: 225,
            edge_filter: OneSidedEdgeFilter::default(),
            num4_far: 0,
        },
        IntraEdgeAvailability::new(false, false),
    )
    .unwrap();
    for r in 0..8 {
        for c in 0..8 {
            let s = ws.reconstructed_sample(PlaneId::Y, c, r).unwrap();
            assert!((127..=129).contains(&s), "unexpected IBP sample {s}");
        }
    }
}

#[test]
fn cardinal_and_mrl_blocks_clamp_frame_edges_and_fallbacks() {
    let blk = zero_block();
    let mut ws = seeded_ws(64, 64);
    reconstruct_cardinal_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (32, 0), (5, 6)),
        IntraCardinalDirection::Horizontal,
        IntraEdgeAvailability::new(false, true),
    )
    .unwrap();
    for r in 0..64 {
        let left = ws.reconstructed_sample(PlaneId::Y, 31, r).unwrap();
        assert_eq!(ws.reconstructed_sample(PlaneId::Y, 32, r).unwrap(), left);
        assert_eq!(ws.reconstructed_sample(PlaneId::Y, 63, r).unwrap(), left);
    }

    let mut ws_no_left = seeded_ws(64, 64);
    let corner = ws_no_left.reconstructed_sample(PlaneId::Y, 0, 3).unwrap();
    reconstruct_cardinal_block(
        test_backend(),
        &mut ws_no_left,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 4), (5, 5)),
        IntraCardinalDirection::Horizontal,
        IntraEdgeAvailability::new(true, false),
    )
    .unwrap();
    assert_eq!(
        ws_no_left.reconstructed_sample(PlaneId::Y, 15, 20).unwrap(),
        corner
    );

    for (dir, x, y) in [
        (IntraCardinalDirection::Horizontal, 16, 20),
        (IntraCardinalDirection::Vertical, 20, 16),
    ] {
        let mut ws_mrl = seeded_ws(48, 48);
        reconstruct_cardinal_mrl_luma_block(
            test_backend(),
            &mut ws_mrl,
            blk.view(&[]),
            target_8(PlaneId::Y, (x, y), (5, 5)).with_luma(
                false,
                Some(LumaTransformTypeContext::new(IntraYMode::Vertical, 0)),
            ),
            dir,
            OneSidedMrl {
                mrl_index: 3,
                above_mrl_index: 3,
                secondary_mrl: true,
            },
            IntraEdgeAvailability::new(true, true),
        )
        .unwrap();
    }
}

#[test]
fn middle_directional_clamps_right_edge_columns() {
    let blk = zero_block();
    for mrl in [None, Some(3)] {
        for have_left in [true, false] {
            let mut outputs = Vec::new();
            for frame_w in [270, 272] {
                let mut ws = new_general_intra_workspace::<u8>(
                    frame_w,
                    32,
                    BitDepth::Eight,
                    PixelFormat::Yuv420,
                )
                .unwrap();
                for r in 0..32 {
                    for c in 0..frame_w {
                        ws.set_reconstructed_sample(
                            PlaneId::Y,
                            c,
                            r,
                            ((c.min(269) + r * 3) % 200 + 20) as u8,
                        )
                        .unwrap();
                    }
                }
                let avail = IntraEdgeAvailability::new(true, have_left);
                if let Some(mrl_index) = mrl {
                    reconstruct_middle_luma_mrl_block(
                        test_backend(),
                        &mut ws,
                        blk.view(&[]),
                        target_8(PlaneId::Y, (264, 16), (3, 3)),
                        113,
                        OneSidedMrl {
                            mrl_index,
                            above_mrl_index: mrl_index,
                            secondary_mrl: true,
                        },
                        false,
                        avail,
                    )
                    .unwrap();
                } else {
                    reconstruct_middle_block(
                        test_backend(),
                        &mut ws,
                        blk.view(&[]),
                        target_8(PlaneId::Y, (264, 16), (3, 3)),
                        113,
                        avail,
                        TwoSidedMiddleEdgeFilters::default(),
                    )
                    .unwrap();
                }
                let mut out = Vec::new();
                for r in 16..24 {
                    for c in 264..270 {
                        out.push(ws.reconstructed_sample(PlaneId::Y, c, r).unwrap());
                    }
                }
                outputs.push(out);
            }
            assert_eq!(outputs[0], outputs[1]);
        }
    }
}

#[test]
fn dc_smooth_paeth_dip_and_chroma_dispatch_cover_all_modes() {
    let blk = zero_block();
    let mut ws = seeded_ws(32, 32);
    let avail = IntraEdgeAvailability::new(true, true);
    reconstruct_dc_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (8, 8), (3, 3)),
        true,
        avail,
    )
    .unwrap();
    for mode in [
        splot_recon::IntraSmoothMode::Smooth,
        splot_recon::IntraSmoothMode::SmoothVertical,
        splot_recon::IntraSmoothMode::SmoothHorizontal,
    ] {
        reconstruct_smooth_block(
            test_backend(),
            &mut ws,
            blk.view(&[]),
            target_8(PlaneId::Y, (8, 8), (3, 3)),
            mode,
            (1, 1),
            avail,
        )
        .unwrap();
    }
    reconstruct_paeth_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (8, 8), (3, 3)),
        avail,
    )
    .unwrap();
    reconstruct_luma_dip_block(
        test_backend(),
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (8, 8), (3, 3)),
        0,
        false,
        (1, 1),
        avail,
    )
    .unwrap();
    for mode in [
        SupportedChromaMode::Dc,
        SupportedChromaMode::Smooth,
        SupportedChromaMode::SmoothVertical,
        SupportedChromaMode::SmoothHorizontal,
        SupportedChromaMode::Paeth,
        SupportedChromaMode::D113,
        SupportedChromaMode::D135,
        SupportedChromaMode::D157,
        SupportedChromaMode::Vertical,
        SupportedChromaMode::Horizontal,
        SupportedChromaMode::D45,
        SupportedChromaMode::D67,
        SupportedChromaMode::D203,
    ] {
        reconstruct_general_intra_chroma_block_into(
            test_backend(),
            &mut ws,
            blk.view(&[]),
            IntraTarget::from_log2(PlaneId::U, (4, 4), (2, 2), 0, BitDepth::Eight).unwrap(),
            mode,
            (1, 1),
            false,
            avail,
        )
        .unwrap();
    }
}
