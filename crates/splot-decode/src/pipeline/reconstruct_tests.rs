// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for general intra block reconstruction ([`super`]).

use super::*;
use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, IntraYMode, LumaTransformTypeContext,
    SupportedChromaMode,
};
use crate::test_support::test_backend;
use splot_recon::{CurrentFrameSurface, IntraCardinalDirection, PixelFormat};

fn zero_block() -> LumaCoeffBlock {
    LumaCoeffBlock::empty(0, false)
}

fn target_8(plane: PlaneId, pos: (usize, usize), log2: (u32, u32)) -> IntraTarget {
    IntraTarget::from_log2(plane, pos, log2, 0, BitDepth::Eight).unwrap()
}

fn make_ws(w: usize, h: usize, sample: impl Fn(usize, usize) -> u8) -> CurrentFrameWorkspace<u8> {
    let mut ws =
        new_general_intra_workspace::<u8>(w, h, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    for r in 0..h {
        for c in 0..w {
            ws.set_reconstructed_sample(PlaneId::Y, c, r, sample(c, r))
                .unwrap();
        }
    }
    ws
}

fn seeded_ws(w: usize, h: usize) -> CurrentFrameWorkspace<u8> {
    make_ws(w, h, |c, r| {
        ((c.min(w.saturating_sub(2)) + r * 3) % 200 + 20) as u8
    })
}

#[test]
fn inter_sec_tx_secondary_mrl_and_fail_atomic_edge_errors() {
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
        let mut ws = make_ws(64, 16, |_, _| 42);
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

    for (lw, lh, expected, calls) in [(2, 2, 76, 1), (2, 3, 113, 2), (3, 2, 113, 2)] {
        let mut ws = make_ws(16, 16, |_, _| 0);
        let size = IntraRectBlockSize::new(lw, lh).unwrap();
        let mut n = 0;
        let pred = crate::test_support::with_auto_backend!(b => {
            super::build_mrl_luma_prediction(b, &mut ws, size, true, |_, sec, out| {
                n += 1;
                out.fill(if sec { 150 } else { 76 });
                Ok(())
            })
        })
        .unwrap();
        assert!(n == calls && pred.iter().all(|&s| s == expected));
    }

    let mut ws = make_ws(16, 16, |_, _| 37);
    let (before_y, before_u) = (
        ws.samples(PlaneId::Y).unwrap().to_vec(),
        ws.samples(PlaneId::U).unwrap().to_vec(),
    );
    let blk = zero_block();
    let b = test_backend();
    let is_edge_err = |r: core::result::Result<(), GeneralIntraResidualError>| {
        matches!(
            r,
            Err(GeneralIntraResidualError::InvalidDirectionalEdgeState)
        )
    };
    for (p, pos, ang, above, mrl, av) in [
        (
            PlaneId::Y,
            (4, 0),
            45,
            true,
            OneSidedMrl::default(),
            IntraEdgeAvailability::new(true, false),
        ),
        (
            PlaneId::Y,
            (0, 4),
            203,
            false,
            OneSidedMrl::default(),
            IntraEdgeAvailability::new(false, true),
        ),
        (
            PlaneId::U,
            (4, 4),
            45,
            true,
            OneSidedMrl {
                mrl_index: 1,
                above_mrl_index: 1,
                secondary_mrl: false,
            },
            IntraEdgeAvailability::new(true, true),
        ),
    ] {
        assert!(is_edge_err(reconstruct_one_sided_block(
            b,
            &mut ws,
            blk.view(&[]),
            target_8(p, pos, (2, 2)),
            ang,
            above,
            0,
            mrl,
            av,
            OneSidedEdgeFilter::default(),
        )));
    }
    let both = IntraEdgeAvailability::new(true, true);
    assert!(is_edge_err(reconstruct_middle_block(
        b,
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 4), (2, 2)),
        135,
        both,
        TwoSidedMiddleEdgeFilters::default(),
    )));
    assert!(is_edge_err(reconstruct_luma_dip_block(
        b,
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 4), (2, 2)),
        0,
        false,
        (0, 0),
        both,
    )));
    assert_eq!(ws.samples(PlaneId::Y).unwrap(), before_y);
    assert_eq!(ws.samples(PlaneId::U).unwrap(), before_u);
}

#[test]
fn fallbacks_ibp_cardinal_mrl_right_edge_and_all_modes() {
    let (b, blk) = (test_backend(), zero_block());
    let (none, both) = (
        IntraEdgeAvailability::new(false, false),
        IntraEdgeAvailability::new(true, true),
    );
    for (ang, above, exp) in [(45, true, 127u8), (203, false, 129)] {
        let mut ws = make_ws(16, 16, |_, _| 0);
        reconstruct_one_sided_block(
            b,
            &mut ws,
            blk.view(&[]),
            target_8(PlaneId::Y, (0, 0), (2, 2)),
            ang,
            above,
            0,
            OneSidedMrl::default(),
            none,
            OneSidedEdgeFilter::default(),
        )
        .unwrap();
        assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), exp);
        if ang == 45 {
            assert!((0..4).all(|r| {
                (0..4).all(|c| ws.reconstructed_sample(PlaneId::Y, c, r).unwrap() == 127)
            }));
        }
    }

    let mut ws = make_ws(16, 16, |_, _| 0);
    reconstruct_general_intra_chroma_block_into(
        b,
        &mut ws,
        blk.view(&[]),
        target_8(PlaneId::U, (0, 0), (2, 2)),
        SupportedChromaMode::D45Follow,
        (0, 0),
        false,
        none,
    )
    .unwrap();
    assert!(
        (0..4).all(|r| (0..4).all(|c| ws.reconstructed_sample(PlaneId::U, c, r).unwrap() == 127))
    );

    let mut ws2 = seeded_ws(16, 16);
    reconstruct_one_sided_block(
        b,
        &mut ws2,
        blk.view(&[]),
        target_8(PlaneId::Y, (4, 4), (2, 2)),
        203,
        false,
        1,
        OneSidedMrl::default(),
        both,
        OneSidedEdgeFilter::default(),
    )
    .unwrap();
    assert_ne!(ws2.reconstructed_sample(PlaneId::Y, 4, 4).unwrap(), 0);

    let mut ws_ibp = make_ws(16, 16, |_, _| 0);
    reconstruct_one_sided_ibp_luma_block(
        b,
        &mut ws_ibp,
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
        none,
    )
    .unwrap();
    assert!((0..8).all(|r| {
        (0..8)
            .all(|c| (127..=129).contains(&ws_ibp.reconstructed_sample(PlaneId::Y, c, r).unwrap()))
    }));

    let mut ws_h = seeded_ws(64, 64);
    reconstruct_cardinal_block(
        b,
        &mut ws_h,
        blk.view(&[]),
        target_8(PlaneId::Y, (32, 0), (5, 6)),
        IntraCardinalDirection::Horizontal,
        IntraEdgeAvailability::new(false, true),
    )
    .unwrap();
    for r in 0..64 {
        let left = ws_h.reconstructed_sample(PlaneId::Y, 31, r).unwrap();
        assert_eq!(
            (
                ws_h.reconstructed_sample(PlaneId::Y, 32, r).unwrap(),
                ws_h.reconstructed_sample(PlaneId::Y, 63, r).unwrap()
            ),
            (left, left)
        );
    }

    let mut ws_nl = seeded_ws(64, 64);
    let corner = ws_nl.reconstructed_sample(PlaneId::Y, 0, 3).unwrap();
    reconstruct_cardinal_block(
        b,
        &mut ws_nl,
        blk.view(&[]),
        target_8(PlaneId::Y, (0, 4), (5, 5)),
        IntraCardinalDirection::Horizontal,
        IntraEdgeAvailability::new(true, false),
    )
    .unwrap();
    assert_eq!(
        ws_nl.reconstructed_sample(PlaneId::Y, 15, 20).unwrap(),
        corner
    );

    for (dir, pos) in [
        (IntraCardinalDirection::Horizontal, (16, 20)),
        (IntraCardinalDirection::Vertical, (20, 16)),
    ] {
        let mut ws_mrl = seeded_ws(48, 48);
        reconstruct_cardinal_mrl_luma_block(
            b,
            &mut ws_mrl,
            blk.view(&[]),
            target_8(PlaneId::Y, pos, (5, 5)).with_luma(
                false,
                Some(LumaTransformTypeContext::new(IntraYMode::Vertical, 0)),
            ),
            dir,
            OneSidedMrl {
                mrl_index: 3,
                above_mrl_index: 3,
                secondary_mrl: true,
            },
            both,
        )
        .unwrap();
    }

    for mrl in [None, Some(3)] {
        for have_left in [true, false] {
            let outs: Vec<Vec<u8>> = [270, 272]
                .into_iter()
                .map(|fw| {
                    let mut ws = make_ws(fw, 32, |c, r| ((c.min(269) + r * 3) % 200 + 20) as u8);
                    let av = IntraEdgeAvailability::new(true, have_left);
                    if let Some(m) = mrl {
                        reconstruct_middle_luma_mrl_block(
                            b,
                            &mut ws,
                            blk.view(&[]),
                            target_8(PlaneId::Y, (264, 16), (3, 3)),
                            113,
                            OneSidedMrl {
                                mrl_index: m,
                                above_mrl_index: m,
                                secondary_mrl: true,
                            },
                            false,
                            av,
                        )
                        .unwrap();
                    } else {
                        reconstruct_middle_block(
                            b,
                            &mut ws,
                            blk.view(&[]),
                            target_8(PlaneId::Y, (264, 16), (3, 3)),
                            113,
                            av,
                            TwoSidedMiddleEdgeFilters::default(),
                        )
                        .unwrap();
                    }
                    (16..24)
                        .flat_map(|r| (264..270).map(move |c| (c, r)))
                        .map(|(c, r)| ws.reconstructed_sample(PlaneId::Y, c, r).unwrap())
                        .collect()
                })
                .collect();
            assert_eq!(outs[0], outs[1]);
        }
    }

    let mut ws = seeded_ws(32, 32);
    let t = target_8(PlaneId::Y, (8, 8), (3, 3));
    reconstruct_dc_block(b, &mut ws, blk.view(&[]), t, true, both).unwrap();
    for m in [
        splot_recon::IntraSmoothMode::Smooth,
        splot_recon::IntraSmoothMode::SmoothVertical,
        splot_recon::IntraSmoothMode::SmoothHorizontal,
    ] {
        reconstruct_smooth_block(b, &mut ws, blk.view(&[]), t, m, (1, 1), both).unwrap();
    }
    reconstruct_paeth_block(b, &mut ws, blk.view(&[]), t, both).unwrap();
    reconstruct_luma_dip_block(b, &mut ws, blk.view(&[]), t, 0, false, (1, 1), both).unwrap();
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
            b,
            &mut ws,
            blk.view(&[]),
            target_8(PlaneId::U, (4, 4), (2, 2)),
            mode,
            (1, 1),
            false,
            both,
        )
        .unwrap();
    }
}
