// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for general intra block reconstruction ([`super`]).

use super::*;
use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, IntraYMode, LumaTransformTypeContext,
    SupportedChromaMode,
};
use splot_recon::CurrentFrameSurface;

#[path = "reconstruct_tests/directional_edge.rs"]
mod directional_edge;
#[path = "reconstruct/edge_tests.rs"]
mod edge_tests;

impl IntraEdgeAvailability {
    const fn all() -> Self {
        Self {
            above: true,
            left: true,
        }
    }
}

/// An `all_zero` (`txb_skip`) luma block: reconstruction writes the bare
/// §7.13.2 prediction (zero residual), the only kind these cardinal
/// rect/transpose guards exercise.
fn all_zero_luma_block() -> LumaCoeffBlock {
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

#[test]
fn inter_secondary_transform_applies_parsed_sec_tx_type() {
    let mut quant = vec![0; 32 * 16];
    quant[0] = 1;
    quant[33] = 1;
    quant[64] = 1;
    quant[96] = 2;
    let block = LumaCoeffBlock {
        eob: 7,
        scan_order: false,
        #[cfg(feature = "block-evidence")]
        coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
        quant_start: 0,
        quant_len: quant.len() as u16,
        zero_tail: 0,
        intra_ist: Some(crate::bitstream::tile_payload::IntraIstSyntax {
            sec_tx_type: 3,
            most_probable_stx_set: None,
        }),
        cctx_type: None,
        plane_tx_type: 0,
        use_tcq: true,
        lossless: false,
    };
    let reconstruct = |block: CoeffBlock<'_>| {
        let mut workspace =
            new_general_intra_workspace::<u8>(64, 16, BitDepth::Eight, PixelFormat::Yuv420)
                .unwrap();
        workspace
            .write_rect_block_with(
                crate::test_support::test_backend(),
                PlaneId::Y,
                0,
                0,
                IntraRectBlockSize::new(6, 4).unwrap(),
                &[42; 64 * 16],
            )
            .unwrap();
        let result = reconstruct_inter_block_residual_rect_into(
            &mut CurrentFrameSurface::Frame(&mut workspace),
            block,
            PlaneId::Y,
            0,
            0,
            6,
            4,
            215,
            true,
            true,
        );
        result.map(|()| workspace.reconstructed_sample(PlaneId::Y, 0, 0).unwrap())
    };

    assert_eq!(reconstruct(block.view(&quant)).unwrap(), 40);
    let mut missing_intra_ist = block.clone();
    missing_intra_ist.intra_ist = None;
    assert_eq!(reconstruct(missing_intra_ist.view(&quant)).unwrap(), 76);
    let mut wrong_plane_tx_type = block;
    wrong_plane_tx_type.plane_tx_type = 1;
    assert!(reconstruct(wrong_plane_tx_type.view(&quant)).is_err());
}

#[test]
fn cardinal_mrl_luma_applies_intra_secondary_transform() {
    let mut quant = vec![0; 32 * 16];
    quant[0] = 1;
    quant[33] = 1;
    quant[64] = 1;
    quant[96] = 2;
    let block = LumaCoeffBlock {
        eob: 7,
        scan_order: false,
        #[cfg(feature = "block-evidence")]
        coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
        quant_start: 0,
        quant_len: quant.len() as u16,
        zero_tail: 0,
        intra_ist: Some(crate::bitstream::tile_payload::IntraIstSyntax {
            sec_tx_type: 3,
            most_probable_stx_set: Some(5),
        }),
        cctx_type: None,
        plane_tx_type: 0,
        use_tcq: true,
        lossless: false,
    };
    let reconstruct = |block: CoeffBlock<'_>| {
        let mut workspace =
            new_general_intra_workspace::<u8>(32, 16, BitDepth::Eight, PixelFormat::Yuv420)
                .unwrap();
        crate::test_support::with_auto_backend!(backend => {
            reconstruct_general_intra_cardinal_mrl_luma_block_into(
                backend,
                &mut workspace,
                block,
                IntraCardinalDirection::Vertical,
                0,
                0,
                5,
                4,
                215,
                0,
                0,
                false,
                true,
                LumaTransformTypeContext::new(IntraYMode::Dc, 0),
                IntraEdgeAvailability {
                    above: false,
                    left: false,
                },
            )
        })
        .unwrap();
        (0..16)
            .flat_map(|y| {
                let workspace = &workspace;
                (0..32).map(move |x| workspace.reconstructed_sample(PlaneId::Y, x, y).unwrap())
            })
            .collect::<Vec<_>>()
    };

    let with_ist = reconstruct(block.view(&quant));
    let mut without_ist = block;
    without_ist.intra_ist = None;
    assert_ne!(with_ist, reconstruct(without_ist.view(&quant)));
}

#[test]
fn inter_residual_reconstruction_clips_bottom_edge_overhang() {
    let mut quant = vec![0; 16];
    quant[0] = 1;
    let block = LumaCoeffBlock {
        eob: 1,
        scan_order: false,
        #[cfg(feature = "block-evidence")]
        coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
        quant_start: 0,
        quant_len: quant.len() as u16,
        zero_tail: 0,
        intra_ist: None,
        cctx_type: None,
        plane_tx_type: 0,
        use_tcq: false,
        lossless: false,
    };
    let mut full =
        new_general_intra_workspace::<u8>(8, 8, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let mut cropped =
        new_general_intra_workspace::<u8>(8, 6, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let prediction = [100; 16];
    let block_size = IntraRectBlockSize::new(2, 2).unwrap();
    full.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        0,
        4,
        block_size,
        &prediction,
    )
    .unwrap();
    cropped
        .write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            0,
            4,
            block_size,
            &prediction,
        )
        .unwrap();

    for workspace in [&mut full, &mut cropped] {
        reconstruct_inter_block_residual_rect_into(
            &mut CurrentFrameSurface::Frame(workspace),
            block.view(&quant),
            PlaneId::Y,
            0,
            4,
            2,
            2,
            80,
            false,
            false,
        )
        .unwrap();
    }

    for y in 4..6 {
        for x in 0..4 {
            assert_eq!(
                cropped.reconstructed_sample(PlaneId::Y, x, y).unwrap(),
                full.reconstructed_sample(PlaneId::Y, x, y).unwrap(),
            );
        }
    }
}

#[test]
fn inter_residual_all_zero_is_noop() {
    let mut workspace =
        new_general_intra_workspace::<u16>(4, 4, BitDepth::Eight, PixelFormat::Monochrome).unwrap();
    workspace
        .write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            0,
            0,
            IntraRectBlockSize::new(2, 2).unwrap(),
            &[20; 16],
        )
        .unwrap();
    let before = workspace.samples(PlaneId::Y).unwrap().to_vec();
    reconstruct_inter_block_residual_rect_into(
        &mut CurrentFrameSurface::Frame(&mut workspace),
        all_zero_luma_block().view(&[]),
        PlaneId::U,
        usize::MAX,
        usize::MAX,
        2,
        2,
        80,
        false,
        false,
    )
    .unwrap();
    assert_eq!(workspace.samples(PlaneId::Y).unwrap(), before);
}

#[test]
fn intra_residual_error_does_not_publish_or_lose_scratch_storage() {
    let mut workspace =
        new_general_intra_workspace::<u8>(8, 8, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let block_size = IntraRectBlockSize::new(2, 2).unwrap();
    workspace
        .write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            0,
            0,
            block_size,
            &[23; 16],
        )
        .unwrap();
    let prediction = workspace
        .take_intra_prediction_buffer(
            splot_recon::IntraPredictionScratchBuffer::Primary,
            PlaneId::Y,
            16,
        )
        .unwrap();
    let prediction_allocation = prediction.as_ptr();
    let mut quant = vec![0; 15];
    quant[0] = 1;
    let block = LumaCoeffBlock {
        eob: 1,
        scan_order: false,
        #[cfg(feature = "block-evidence")]
        coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
        quant_start: 0,
        quant_len: quant.len() as u16,
        zero_tail: 0,
        intra_ist: None,
        cctx_type: None,
        plane_tx_type: 0,
        use_tcq: false,
        lossless: false,
    };

    let result = crate::test_support::with_auto_backend!(backend => {
        write_intra_prediction_block(
            backend,
            &mut workspace,
            block.view(&quant),
            prediction,
            PlaneId::Y,
            0,
            0,
            block_size,
            64,
            false,
            None,
            None,
            BitDepth::Eight,
        )
    });

    assert!(matches!(
        result,
        Err(GeneralIntraResidualError::QuantLength {
            expected: 16,
            actual: 15,
        })
    ));
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(
                workspace.reconstructed_sample(PlaneId::Y, x, y).unwrap(),
                23
            );
        }
    }
    let prediction = workspace
        .take_intra_prediction_buffer(
            splot_recon::IntraPredictionScratchBuffer::Primary,
            PlaneId::Y,
            16,
        )
        .unwrap();
    assert_eq!(prediction.as_ptr(), prediction_allocation);
    workspace.recycle_intra_prediction_buffer(
        splot_recon::IntraPredictionScratchBuffer::Primary,
        prediction,
    );
}

/// Lays an `above_row` pattern (length `width`) so that workspace row `edge_y` is
/// that pattern over `x[0, width)`. Writes a `width x 4` block at `(0, edge_y-3)`
/// whose every row carries the pattern (so its bottom row `edge_y` does too).
fn lay_above_row(ws: &mut CurrentFrameWorkspace<u8>, edge_y: usize, log2_w: u8, pattern: &[u8]) {
    let width = 1usize << log2_w;
    let samples: Vec<u8> = (0..4).flat_map(|_| pattern.iter().copied()).collect();
    let size = IntraRectBlockSize::new(log2_w, 2).unwrap();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        0,
        edge_y - 3,
        size,
        &samples,
    )
    .unwrap();
    debug_assert_eq!(width, pattern.len());
}

/// Lays a `left_col` pattern (length `height`) so that workspace column `edge_x`
/// is that pattern over `y[0, height)`. Writes a `4 x height` block at
/// `(edge_x-3, 0)` whose every column carries the pattern (so its rightmost
/// column `edge_x` does too).
fn lay_left_col(ws: &mut CurrentFrameWorkspace<u8>, edge_x: usize, log2_h: u8, pattern: &[u8]) {
    let height = 1usize << log2_h;
    let mut samples = vec![0u8; 4 * height];
    for (row, &v) in pattern.iter().enumerate() {
        for col in 0..4 {
            samples[row * 4 + col] = v;
        }
    }
    let size = IntraRectBlockSize::new(2, log2_h).unwrap();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        edge_x - 3,
        0,
        size,
        &samples,
    )
    .unwrap();
}

fn workspace_with_u_dc_edges() -> CurrentFrameWorkspace<u8> {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv422).unwrap();
    let above = [80, 84, 91, 99, 107, 110, 116, 122];
    let mut above_block = vec![17u8; 16 * 4];
    for row in 0..4 {
        for (col, &sample) in above.iter().enumerate() {
            above_block[row * 16 + 4 + col] = sample;
        }
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::U,
        4,
        4,
        IntraRectBlockSize::new(4, 2).unwrap(),
        &above_block,
    )
    .unwrap();

    let left = [40, 48, 53, 61, 67, 76, 83, 91];
    let mut left_block = vec![23u8; 4 * 8];
    for (row, &sample) in left.iter().enumerate() {
        left_block[row * 4 + 3] = sample;
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::U,
        4,
        8,
        IntraRectBlockSize::new(2, 3).unwrap(),
        &left_block,
    )
    .unwrap();
    ws
}

#[test]
fn chroma_dc_dispatch_applies_ibp_when_sequence_enables_it() {
    let mut via_chroma = workspace_with_u_dc_edges();
    let mut via_rect = workspace_with_u_dc_edges();
    let mut without_ibp = workspace_with_u_dc_edges();
    let block = all_zero_luma_block();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_chroma_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut via_chroma,
            block.view(&[]),
            PlaneId::U,
            8,
            8,
            3,
            3,
            0,
            crate::bitstream::tile_payload::SupportedChromaMode::Dc,
            None,
            0,
            0,
            true,
            IntraEdgeAvailability::all(),
            BitDepth::Eight,
        )
    })
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_block_rect_into(
            backend,
            &mut via_rect,
            block.view(&[]),
            PlaneId::U,
            8,
            8,
            3,
            3,
            0,
            false,
            true,
            None,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_chroma_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut without_ibp,
            block.view(&[]),
            PlaneId::U,
            8,
            8,
            3,
            3,
            0,
            crate::bitstream::tile_payload::SupportedChromaMode::Dc,
            None,
            0,
            0,
            false,
            IntraEdgeAvailability::all(),
            BitDepth::Eight,
        )
    })
    .unwrap();

    let mut ibp_is_observable = false;
    for row in 0..8 {
        for col in 0..8 {
            let got = via_chroma
                .reconstructed_sample(PlaneId::U, 8 + col, 8 + row)
                .unwrap();
            assert_eq!(
                got,
                via_rect
                    .reconstructed_sample(PlaneId::U, 8 + col, 8 + row)
                    .unwrap(),
                "chroma DC dispatch must forward the IBP DC predictor at ({col},{row})"
            );
            if got
                != without_ibp
                    .reconstructed_sample(PlaneId::U, 8 + col, 8 + row)
                    .unwrap()
            {
                ibp_is_observable = true;
            }
        }
    }
    assert!(ibp_is_observable);
}

/// §7.13.2.1: MRL 2 at (8, 8) reads ascending row 5; adjacent rows 6/7
/// contain 200. D45 copies `AboveRow[i + 3 + j]`, exposing the row offset.
#[test]
fn zone1_d45_mrl_index_2_reads_the_offset_above_reference_line() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let mut block = vec![200u8; 32 * 4];
    for c in 0..32 {
        block[32 + c] = 10 + 4 * c as u8; // row index 1 within the block == row 5
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        0,
        4,
        IntraRectBlockSize::new(5, 2).unwrap(),
        &block,
    )
    .unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 8, 5).unwrap(), 42);
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 8, 7).unwrap(), 200);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            45,
            PlaneId::Y,
            8,
            8,
            2,
            2,
            0,
            2, // num4_above_right: cover the maxBase = 11 above-right reads (x up to 19)
            OneSidedAboveMrl {
                mrl_index: 2,
                above_mrl_index: 2,
            },
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    let got: Vec<u8> = (0..4)
        .flat_map(|r| (0..4).map(move |c| (r, c)))
        .map(|(r, c)| ws.reconstructed_sample(PlaneId::Y, 8 + c, 8 + r).unwrap())
        .collect();
    let expected: Vec<u8> = (0..4)
        .flat_map(|i| (0..4).map(move |j| 54 + 4 * (i + j) as u8))
        .collect();
    assert_eq!(got, expected);
    assert!(!got.contains(&200));
}

#[test]
fn zone1_above_edge_uses_first_above_sample_as_corner_at_first_column() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let pattern: Vec<u8> = (0..16).map(|i| 20 + i).collect();
    lay_above_row(&mut ws, 7, 4, &pattern);

    let edge = crate::test_support::with_auto_backend!(backend => {
        build_one_sided_above_idif_edge(
            backend,
            &ws,
            PlaneId::Y,
            0,
            8,
            4,
            4,
            1,
            0,
            0,
            IntraEdgeAvailability::all(),
            BitDepth::Eight,
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    assert_eq!(edge[0], pattern[0]);
    assert_eq!(edge[1], pattern[0]);
    assert_eq!(edge[2], pattern[0]);
    assert_eq!(edge[3], pattern[1]);
}

#[test]
fn zone1_above_edge_does_not_read_corner_across_tile_boundary() {
    let mut ws =
        new_general_intra_workspace::<u8>(32, 16, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    ws.set_reconstructed_sample(PlaneId::Y, 7, 7, 200).unwrap();
    for col in 8..24 {
        ws.set_reconstructed_sample(PlaneId::Y, col, 7, 20 + col as u8)
            .unwrap();
    }

    let edge = crate::test_support::with_auto_backend!(backend => {
        build_one_sided_above_idif_edge(
            backend,
            &ws,
            PlaneId::Y,
            8,
            8,
            4,
            4,
            1,
            0,
            0,
            IntraEdgeAvailability {
                above: true,
                left: false,
            },
            BitDepth::Eight,
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    assert_eq!(&edge[..4], &[28, 28, 28, 29]);
}

#[test]
fn one_sided_edge_holds_maximum_u8_mrl3_geometry_inline() {
    let ws =
        new_general_intra_workspace::<u8>(140, 70, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    let edge = crate::test_support::with_auto_backend!(backend => {
        build_one_sided_above_idif_edge(
            backend,
            &ws,
            PlaneId::Y,
            1,
            4,
            64,
            64,
            32,
            3,
            3,
            IntraEdgeAvailability::all(),
            BitDepth::Eight,
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    assert_eq!(edge.len(), 138);
    assert_eq!(edge[0], edge[1]);
    assert_eq!(edge[136], edge[135]);
    assert_eq!(edge[137], edge[135]);
}

#[test]
fn one_sided_edge_holds_maximum_u16_mrl3_fallback_inline() {
    let ws =
        new_general_intra_workspace::<u16>(4, 4, BitDepth::Ten, PixelFormat::Monochrome).unwrap();

    let edge = crate::test_support::with_auto_backend!(backend => {
        build_one_sided_left_idif_edge(
            backend,
            &ws,
            PlaneId::Y,
            0,
            0,
            64,
            64,
            0,
            false,
            3,
            0,
            false,
            BitDepth::Ten,
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    assert_eq!(edge.len(), 138);
    assert_eq!(edge[1], 512);
    assert!(edge[2..].iter().all(|&sample| sample == 513));
}

#[test]
fn one_sided_edge_rejects_oversize_geometry_without_panicking() {
    let ws =
        new_general_intra_workspace::<u8>(4, 4, BitDepth::Eight, PixelFormat::Monochrome).unwrap();

    assert!(matches!(
        crate::test_support::with_auto_backend!(backend => {
            build_one_sided_above_idif_edge(
                backend,
                &ws,
                PlaneId::Y,
                0,
                0,
                usize::MAX,
                1,
                0,
                0,
                0,
                IntraEdgeAvailability {
                    above: false,
                    left: false,
                },
                BitDepth::Eight,
                OneSidedEdgeFilter::default(),
            )
        }),
        Err(GeneralIntraResidualError::InvalidDirectionalEdgeState)
    ));
}

#[test]
fn zone1_d45_mrl_secondary_averages_primary_and_immediate_above_lines() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let mut rows = vec![0u8; 64 * 4];
    for col in 0..64 {
        rows[2 * 64 + col] = 200;
        rows[3 * 64 + col] = 100;
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        0,
        8,
        IntraRectBlockSize::new(6, 2).unwrap(),
        &rows,
    )
    .unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_mrl_secondary_above_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            45,
            8,
            12,
            3,
            3,
            0,
            4,
            OneSidedAboveMrl {
                mrl_index: 1,
                above_mrl_index: 1,
            },
            false,
            LumaTransformTypeContext::new(IntraYMode::Dc, 0),
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for row in 0..8 {
        for col in 0..8 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 8 + col, 12 + row)
                    .unwrap(),
                150
            );
        }
    }
}

#[test]
fn cardinal_mrl_synthesizes_both_missing_edges() {
    for (direction, expected) in [
        (IntraCardinalDirection::Vertical, 127),
        (IntraCardinalDirection::Horizontal, 129),
    ] {
        let mut ws =
            new_general_intra_workspace::<u8>(16, 16, BitDepth::Eight, PixelFormat::Yuv420)
                .unwrap();
        crate::test_support::with_auto_backend!(backend => {
            reconstruct_general_intra_cardinal_mrl_luma_block_into(
                backend,
                &mut ws,
                all_zero_luma_block().view(&[]),
                direction,
                0,
                0,
                2,
                2,
                0,
                3,
                0,
                false,
                false,
                LumaTransformTypeContext::new(IntraYMode::Dc, 0),
                IntraEdgeAvailability {
                    above: false,
                    left: false,
                },
            )
        })
        .unwrap();

        for row in 0..4 {
            for col in 0..4 {
                assert_eq!(
                    ws.reconstructed_sample(PlaneId::Y, col, row).unwrap(),
                    expected,
                );
            }
        }
    }
}

#[test]
fn zone3_mrl_without_left_uses_above_mrl_row() {
    let mut ws =
        new_general_intra_workspace::<u8>(16, 16, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    lay_above_row(&mut ws, 7, 4, &[201; 16]);
    ws.set_reconstructed_sample(PlaneId::Y, 0, 5, 73).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_left_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            203,
            PlaneId::Y,
            0,
            8,
            2,
            2,
            0,
            0,
            true,
            1,
            2,
            false,
            None,
            None,
            IntraEdgeAvailability {
                above: true,
                left: false,
            },
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    for row in 8..12 {
        for col in 0..4 {
            assert_eq!(ws.reconstructed_sample(PlaneId::Y, col, row).unwrap(), 73,);
        }
    }
}

#[test]
fn zone2_mrl_synthesizes_both_missing_edges() {
    let mut ws =
        new_general_intra_workspace::<u8>(16, 16, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_two_sided_middle_luma_mrl_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            135,
            0,
            0,
            2,
            2,
            0,
            3,
            0,
            true,
            false,
            false,
            None,
            IntraEdgeAvailability {
                above: false,
                left: false,
            },
        )
    })
    .unwrap();

    let actual: Vec<u8> = (0..4)
        .flat_map(|row| (0..4).map(move |col| (row, col)))
        .map(|(row, col)| ws.reconstructed_sample(PlaneId::Y, col, row).unwrap())
        .collect();
    assert_eq!(actual, [128; 16]);
}

/// §7.13.2.8: pinned AVM `av2_highbd_dr_prediction_z2_idif_c` samples for
/// pAngle 132 (`dx=56`, `dy=73`), with asymmetric edges and corner, no edge filter.
#[test]
fn zone2_two_sided_p132_interior_leaf_matches_avm_z2_idif() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        4,
        4,
        IntraRectBlockSize::new(2, 2).unwrap(),
        &[190u8; 16],
    )
    .unwrap();
    let above: [u8; 8] = [100, 104, 108, 112, 116, 120, 124, 128];
    let above_block: Vec<u8> = (0..4).flat_map(|_| above.iter().copied()).collect();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        8,
        4,
        IntraRectBlockSize::new(3, 2).unwrap(),
        &above_block,
    )
    .unwrap();
    let left: [u8; 8] = [60, 64, 68, 72, 76, 80, 84, 88];
    let mut col = vec![0u8; 4 * 8];
    for (r, &v) in left.iter().enumerate() {
        for c in 0..4 {
            col[r * 4 + c] = v;
        }
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        4,
        8,
        IntraRectBlockSize::new(2, 3).unwrap(),
        &col,
    )
    .unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_middle_neighbour_rect_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            132,
            PlaneId::Y,
            8,
            8,
            3,
            3,
            0,
            false,
            None,
            None,
            IntraEdgeAvailability {
                above: true,
                left: true,
            },
            TwoSidedMiddleEdgeFilters {
                above: OneSidedEdgeFilter::default(),
                left: OneSidedEdgeFilter::default(),
            },
        )
    })
    .unwrap();

    let got: Vec<u8> = (0..8)
        .flat_map(|r| (0..8).map(move |c| (r, c)))
        .map(|(r, c)| ws.reconstructed_sample(PlaneId::Y, 8 + c, 8 + r).unwrap())
        .collect();
    assert_eq!(
        got,
        [
            181, 96, 104, 108, 112, 116, 120, 125, 77, 169, 94, 105, 109, 113, 117, 121, 58, 93,
            157, 93, 106, 110, 114, 118, 67, 55, 115, 145, 93, 106, 110, 114, 71, 67, 51, 134, 132,
            95, 107, 111, 75, 71, 66, 49, 156, 120, 97, 107, 79, 75, 70, 66, 50, 173, 109, 101, 83,
            79, 74, 70, 65, 53, 190, 100
        ]
    );
}

#[test]
fn zone2_top_row_left_edge_filter_matches_avm_z2_idif() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let left = [
        106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106, 106,
        106, 106, 106, 106, 106, 106, 102, 98, 94, 93, 93, 94, 95, 96,
    ];
    lay_left_col(&mut ws, 3, 5, &left);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_middle_neighbour_rect_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            119,
            PlaneId::Y,
            4,
            0,
            2,
            5,
            0,
            false,
            None,
            None,
            IntraEdgeAvailability {
                above: false,
                left: true,
            },
            TwoSidedMiddleEdgeFilters {
                above: OneSidedEdgeFilter::default(),
                left: OneSidedEdgeFilter {
                    strength: 3,
                    num_px: 33,
                    corner_opposite: None,
                },
            },
        )
    })
    .unwrap();

    #[rustfmt::skip]
    let expected: [[u8; 4]; 32] = [
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [106, 106, 106, 106],
        [106, 106, 106, 106], [104, 106, 106, 106],
        [102, 106, 106, 106], [ 98, 104, 106, 106],
        [ 96, 102, 106, 106], [ 94,  98, 104, 106],
        [ 94,  96, 102, 106], [ 94,  94,  98, 104],
    ];
    for (row, expected_row) in expected.iter().enumerate() {
        for (col, &want) in expected_row.iter().enumerate() {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 4 + col, row).unwrap(),
                want,
                "top-row z2 IDIF sample (col {col}, row {row}) must match AVM"
            );
        }
    }
}

#[test]
fn d135_neighbour_masks_unavailable_tile_above_edge() {
    fn workspace_with_edges(above: u8) -> CurrentFrameWorkspace<u8> {
        let mut ws =
            new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420)
                .unwrap();
        ws.write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            4,
            4,
            IntraRectBlockSize::new(2, 2).unwrap(),
            &[77u8; 16],
        )
        .unwrap();
        ws.write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            8,
            4,
            IntraRectBlockSize::new(3, 2).unwrap(),
            &[above; 32],
        )
        .unwrap();
        let left: [u8; 8] = [88, 91, 94, 97, 100, 103, 106, 109];
        let mut col = vec![0u8; 4 * 8];
        for (row, &value) in left.iter().enumerate() {
            for x in 0..4 {
                col[row * 4 + x] = value;
            }
        }
        ws.write_rect_block_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            4,
            8,
            IntraRectBlockSize::new(2, 3).unwrap(),
            &col,
        )
        .unwrap();
        ws
    }

    fn reconstruct(mut ws: CurrentFrameWorkspace<u8>) -> Vec<u8> {
        crate::test_support::with_auto_backend!(backend => {
            reconstruct_general_intra_directional_neighbour_block_into(
                backend,
                &mut ws,
                all_zero_luma_block().view(&[]),
                SupportedDirectionalLumaMode::D135,
                PlaneId::Y,
                8,
                8,
                3,
                0,
                false,
                None,
                IntraEdgeAvailability {
                    above: false,
                    left: true,
                },
            )
        })
        .unwrap();
        (0..8)
            .flat_map(|row| (0..8).map(move |col| (row, col)))
            .map(|(row, col)| {
                ws.reconstructed_sample(PlaneId::Y, 8 + col, 8 + row)
                    .unwrap()
            })
            .collect()
    }

    let low_above = reconstruct(workspace_with_edges(12));
    let high_above = reconstruct(workspace_with_edges(240));
    assert_eq!(
        low_above, high_above,
        "tile-unavailable above samples must be ignored by D135 neighbour reconstruction"
    );
}

/// §7.13.2.1: D203 reads corner (7, 7), value 200, rather than column top
/// (7, 8). Pinned AVM `av2_highbd_dr_prediction_z3_idif_c` output uses dy=24
/// and the unfiltered 4-tap IDIF; the wrong corner yields 53 instead of 39.
#[test]
fn zone3_d203_interior_leaf_reads_diagonal_above_left_corner() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        4,
        4,
        IntraRectBlockSize::new(2, 2).unwrap(),
        &[200u8; 16],
    )
    .unwrap();
    let left: [u8; 8] = [50, 60, 70, 80, 90, 100, 110, 120];
    let mut col = vec![0u8; 4 * 8];
    for (r, &v) in left.iter().enumerate() {
        for c in 0..4 {
            col[r * 4 + c] = v;
        }
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        4,
        8,
        IntraRectBlockSize::new(2, 3).unwrap(),
        &col,
    )
    .unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 7, 7).unwrap(), 200);
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 7, 8).unwrap(), 50);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_left_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            203,
            PlaneId::Y,
            8,
            8,
            3,
            3,
            0,
            0,
            true,
            0,
            0,
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    let row0: Vec<u8> = (0..8)
        .map(|c| ws.reconstructed_sample(PlaneId::Y, 8 + c, 8).unwrap())
        .collect();
    assert_eq!(row0, [39, 48, 61, 65, 69, 72, 76, 80]);
}

/// §7.13.2.1: MRL 1 at (16, 16) reads column 14 and corner (14, 15).
/// The independent AVM `av2_highbd_dr_prediction_z3_idif_c` calculation uses
/// dy=24, `y_c=dy*(1+MrlIndex+c)`, `base=(y_c>>6)+r`, `shift=(y_c>>1)&0x1F`,
/// and `maxBase=w+h-1+(MrlIndex<<1)=17`. FILTER is §7.13.2.8 Dr_Interp_Filter.
#[test]
fn zone3_d203_mrl_index_1_matches_inline_avm_z3_idif_reference() {
    const FILTER: [[i32; 4]; 32] = [
        [0, 128, 0, 0],
        [-2, 127, 4, -1],
        [-3, 125, 8, -2],
        [-5, 123, 13, -3],
        [-6, 121, 17, -4],
        [-7, 118, 22, -5],
        [-9, 116, 27, -6],
        [-9, 112, 32, -7],
        [-10, 109, 37, -8],
        [-11, 106, 41, -8],
        [-11, 102, 46, -9],
        [-12, 98, 52, -10],
        [-12, 94, 56, -10],
        [-12, 90, 61, -11],
        [-12, 85, 66, -11],
        [-12, 81, 71, -12],
        [-12, 76, 76, -12],
        [-12, 71, 81, -12],
        [-11, 66, 85, -12],
        [-11, 61, 90, -12],
        [-10, 56, 94, -12],
        [-10, 52, 98, -12],
        [-9, 46, 102, -11],
        [-8, 41, 106, -11],
        [-8, 37, 109, -10],
        [-7, 32, 112, -9],
        [-6, 27, 116, -9],
        [-5, 22, 118, -7],
        [-4, 17, 121, -6],
        [-3, 13, 123, -5],
        [-2, 8, 125, -3],
        [-1, 4, 127, -2],
    ];
    const DY: i64 = 24; // dr_intra_derivative[270 - 203]
    const MRL: i64 = 1;
    const W: usize = 8;
    const H: usize = 8;
    let corner: i64 = 200;
    let left_col: Vec<i64> = (0..32).map(|i| 40 + 3 * i as i64).collect(); // ascending col 14
    let max_base = W + H - 1 + (MRL as usize) * 2; // logical edge: slot 0 = -2, slot 1 = corner
    let mut edge = vec![0i64; max_base + 5];
    edge[1] = corner;
    for i in 0..=max_base {
        edge[i + 2] = *left_col.get(i).unwrap_or(left_col.last().unwrap());
    }
    edge[0] = edge[1];
    edge[max_base + 3] = edge[max_base + 2];
    edge[max_base + 4] = edge[max_base + 2];
    let edge_at = |logical: i64| edge[(logical + 2) as usize];

    let reference: Vec<u8> = (0..H)
        .flat_map(|r| (0..W).map(move |c| (r, c)))
        .map(|(r, c)| {
            let y_c = DY * (1 + MRL + c as i64);
            let base = (y_c >> 6) + r as i64;
            let shift = ((y_c >> 1) & 0x1F) as usize;
            if base <= max_base as i64 {
                let taps = FILTER[shift];
                let mut sum = 0i64;
                for (t, &tap) in taps.iter().enumerate() {
                    sum += i64::from(tap) * edge_at(base + t as i64 - 1);
                }
                (((sum + 64) >> 7).clamp(0, 255)) as u8
            } else {
                edge_at(max_base as i64) as u8
            }
        })
        .collect();

    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        12,
        12,
        IntraRectBlockSize::new(2, 2).unwrap(),
        &[200u8; 16],
    )
    .unwrap();
    let mut col_block = vec![0u8; 4 * 32];
    for (r, &v) in left_col.iter().enumerate() {
        for c in 0..4 {
            col_block[r * 4 + c] = v as u8;
        }
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        12,
        16,
        IntraRectBlockSize::new(2, 5).unwrap(),
        &col_block,
    )
    .unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 14, 15).unwrap(), 200);
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 14, 16).unwrap(), 40);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_left_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            203,
            PlaneId::Y,
            16,
            16,
            3,
            3,
            0,
            2, // num4_below_left: cover the maxBase = 17 below-left reads (rows up to 39)
            true,
            1, // mrl_index
            1, // above_mrl_index
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    let got: Vec<u8> = (0..H)
        .flat_map(|r| (0..W).map(move |c| (r, c)))
        .map(|(r, c)| ws.reconstructed_sample(PlaneId::Y, 16 + c, 16 + r).unwrap())
        .collect();
    assert_eq!(got, reference);
}

#[test]
fn zone2_mrl_middle_left_edge_synthesizes_left_from_above() {
    let mut ws =
        new_general_intra_workspace::<u8>(32, 32, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    lay_above_row(&mut ws, 14, 4, &[73; 16]);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_two_sided_middle_luma_mrl_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            91,
            0,
            16,
            2,
            4,
            0,
            1,
            1,
            false,
            false,
            false,
            None,
            IntraEdgeAvailability {
                above: true,
                left: false,
            },
        )
    })
    .unwrap();

    for row in 0..16 {
        for col in 0..4 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, col, 16 + row).unwrap(),
                73,
                "sample ({col},{})",
                16 + row,
            );
        }
    }
}

#[test]
fn two_sided_middle_mrl_clamps_bottom_edge_extension() {
    let mut full =
        new_general_intra_workspace::<u8>(32, 32, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let mut cropped =
        new_general_intra_workspace::<u8>(32, 24, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    for workspace in [&mut full, &mut cropped] {
        for x in 0..32 {
            workspace
                .set_reconstructed_sample(PlaneId::Y, x, 15, (32 + x) as u8)
                .unwrap();
        }
    }
    for row in 16..32 {
        full.set_reconstructed_sample(PlaneId::Y, 6, row, (40 + row.min(23)) as u8)
            .unwrap();
    }
    for row in 16..24 {
        cropped
            .set_reconstructed_sample(PlaneId::Y, 6, row, (40 + row) as u8)
            .unwrap();
    }

    for workspace in [&mut full, &mut cropped] {
        crate::test_support::with_auto_backend!(backend => {
            reconstruct_general_intra_two_sided_middle_luma_mrl_block_into(
                backend,
                workspace,
                all_zero_luma_block().view(&[]),
                158,
                8,
                16,
                3,
                4,
                121,
                1,
                0,
                true,
                false,
                false,
                None,
                IntraEdgeAvailability::new(true, true),
            )
        })
        .unwrap();
    }

    for y in 16..24 {
        for x in 8..16 {
            assert_eq!(
                cropped.reconstructed_sample(PlaneId::Y, x, y).unwrap(),
                full.reconstructed_sample(PlaneId::Y, x, y).unwrap(),
            );
        }
    }
}

#[test]
fn chroma_middle_prediction_clamps_bottom_edge_extension() {
    let mut full =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let mut cropped =
        new_general_intra_workspace::<u8>(64, 48, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    for workspace in [&mut full, &mut cropped] {
        for x in 0..32 {
            workspace
                .set_reconstructed_sample(PlaneId::U, x, 15, (32 + x) as u8)
                .unwrap();
        }
    }
    for row in 16..32 {
        full.set_reconstructed_sample(PlaneId::U, 7, row, (40 + row.min(23)) as u8)
            .unwrap();
    }
    for row in 16..24 {
        cropped
            .set_reconstructed_sample(PlaneId::U, 7, row, (40 + row) as u8)
            .unwrap();
    }

    for workspace in [&mut full, &mut cropped] {
        crate::test_support::with_auto_backend!(backend => {
            reconstruct_general_intra_middle_neighbour_rect_block_into(
                backend,
                workspace,
                all_zero_luma_block().view(&[]),
                157,
                PlaneId::U,
                8,
                16,
                3,
                4,
                121,
                false,
                None,
                None,
                IntraEdgeAvailability::new(true, true),
                TwoSidedMiddleEdgeFilters {
                    above: OneSidedEdgeFilter::default(),
                    left: OneSidedEdgeFilter::default(),
                },
            )
        })
        .unwrap();
    }

    for y in 16..24 {
        for x in 8..16 {
            assert_eq!(
                cropped.reconstructed_sample(PlaneId::U, x, y).unwrap(),
                full.reconstructed_sample(PlaneId::U, x, y).unwrap(),
            );
        }
    }
}

/// §7.13.2.8: V_PRED copies a varying 64-wide above row into 32 rows,
/// exposing swapped dimensions or a stride of height instead of width.
#[test]
fn rect_cardinal_vertical_64x32_copies_wide_above_row_per_row() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 128, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let above_row: Vec<u8> = (0..64).map(|x| 100 + x as u8).collect();
    lay_above_row(&mut ws, 63, 6, &above_row);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_cardinal_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            IntraCardinalDirection::Vertical,
            PlaneId::Y,
            0,
            64,
            6, // log2_width = 6 -> 64
            5, // log2_height = 5 -> 32
            0,
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for row in 0..32 {
        for col in 0..64 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, col, 64 + row).unwrap(),
                100 + col as u8,
                "V_PRED 64x32 sample ({col},{}) must copy above_row[{col}]",
                64 + row,
            );
        }
    }
}

/// §7.13.2.8: H_PRED fills a 32x64 block from a varying 64-tall left column.
#[test]
fn rect_cardinal_horizontal_32x64_fills_each_row_from_tall_left_column() {
    let mut ws =
        new_general_intra_workspace::<u8>(128, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let left_col: Vec<u8> = (0..64).map(|y| 50 + y as u8).collect();
    lay_left_col(&mut ws, 63, 6, &left_col);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_cardinal_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            IntraCardinalDirection::Horizontal,
            PlaneId::Y,
            64,
            0,
            5, // log2_width = 5 -> 32
            6, // log2_height = 6 -> 64
            0,
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for row in 0..64 {
        for col in 0..32 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 64 + col, row).unwrap(),
                50 + row as u8,
                "H_PRED 32x64 sample ({},{row}) must fill row from left_col[{row}]",
                64 + col,
            );
        }
    }
}

/// §7.13.2.1: without an above row, V_PRED fills 64x32 with `left[0]`.
/// A varying left column distinguishes that fallback from copying `left[i]`.
#[test]
fn rect_cardinal_vertical_64x32_no_above_fallback_is_flat_left_corner() {
    let mut ws =
        new_general_intra_workspace::<u8>(128, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let left_col: Vec<u8> = (0..32).map(|y| 70 + y as u8).collect();
    lay_left_col(&mut ws, 63, 5, &left_col);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_cardinal_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            IntraCardinalDirection::Vertical,
            PlaneId::Y,
            64,
            0,
            6, // log2_width = 6 -> 64
            5, // log2_height = 5 -> 32
            0,
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for row in 0..32 {
        for col in 0..64 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 64 + col, row).unwrap(),
                70,
                "no-above V_PRED 64x32 sample ({},{row}) must be the flat left corner left[0]=70",
                64 + col,
            );
        }
    }
}

/// §7.13.2.1 no-above fallback guard for zone-1 directional luma: with no above
/// row and a real left edge, `AboveRow[i]` is synthesized from the block's
/// top-left left neighbour (`left[0]`) before the D45/D67 one-sided projection.
#[test]
fn zone1_d45_top_edge_synthesizes_above_from_left_corner() {
    let mut ws =
        new_general_intra_workspace::<u8>(96, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let left_col: Vec<u8> = (0..16).map(|y| 91 + y as u8).collect();
    lay_left_col(&mut ws, 63, 4, &left_col);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            36,
            PlaneId::Y,
            64,
            0,
            4,
            4,
            0,
            0,
            OneSidedAboveMrl::default(),
            false,
            None,
            None,
            IntraEdgeAvailability {
                above: false,
                left: true,
            },
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    for row in 0..16 {
        for col in 0..16 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 64 + col, row).unwrap(),
                91,
                "top-row D45 sample ({},{row}) must use synthesized AboveRow from left[0]",
                64 + col,
            );
        }
    }
}

#[test]
fn zone1_d45_top_edge_mrl_uses_offset_left_reference() {
    let mut ws =
        new_general_intra_workspace::<u8>(96, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let adjacent_left: Vec<u8> = vec![200; 16];
    let offset_left: Vec<u8> = (0..16).map(|y| 77 + y as u8).collect();
    lay_left_col(&mut ws, 63, 4, &adjacent_left);
    lay_left_col(&mut ws, 60, 4, &offset_left);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            45,
            PlaneId::Y,
            64,
            0,
            4,
            4,
            0,
            0,
            OneSidedAboveMrl {
                mrl_index: 3,
                above_mrl_index: 0,
            },
            false,
            None,
            None,
            IntraEdgeAvailability {
                above: false,
                left: true,
            },
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    for row in 0..16 {
        for col in 0..16 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 64 + col, row).unwrap(),
                77,
                "top-row MRL sample ({},{row}) must use the offset left reference",
                64 + col,
            );
        }
    }
}

#[test]
fn zone1_d45_top_left_synthesizes_no_neighbour_above_fallback() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            45,
            PlaneId::Y,
            0,
            0,
            4,
            4,
            0,
            0,
            OneSidedAboveMrl::default(),
            false,
            None,
            None,
            IntraEdgeAvailability {
                above: false,
                left: false,
            },
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    for row in 0..16 {
        for col in 0..16 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, col, row).unwrap(),
                127,
                "top-left D45 sample ({col},{row}) must use the no-neighbour above fallback",
            );
        }
    }
}

#[test]
fn zone3_d203_top_left_synthesizes_no_neighbour_left_fallback() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_left_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            203,
            PlaneId::Y,
            0,
            0,
            4,
            4,
            0,
            0,
            false,
            0,
            0,
            false,
            None,
            None,
            IntraEdgeAvailability {
                above: false,
                left: false,
            },
            OneSidedEdgeFilter::default(),
        )
    })
    .unwrap();

    for row in 0..16 {
        for col in 0..16 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, col, row).unwrap(),
                129,
                "top-left D203 sample ({col},{row}) must use the no-neighbour left fallback",
            );
        }
    }
}

/// §7.13.2.1: without a left column, H_PRED fills 32x64 with `above[0]`.
/// A varying above row distinguishes that fallback from copying `above[j]`.
#[test]
fn rect_cardinal_horizontal_32x64_no_left_fallback_is_flat_above_corner() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 128, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let above_row: Vec<u8> = (0..32).map(|x| 80 + x as u8).collect();
    lay_above_row(&mut ws, 63, 5, &above_row);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_cardinal_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            IntraCardinalDirection::Horizontal,
            PlaneId::Y,
            0,
            64,
            5, // log2_width = 5 -> 32
            6, // log2_height = 6 -> 64
            0,
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for row in 0..64 {
        for col in 0..32 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, col, 64 + row).unwrap(),
                80,
                "no-left H_PRED 32x64 sample ({col},{}) must be the flat above corner above[0]=80",
                64 + row,
            );
        }
    }
}

#[test]
fn cardinal_vertical_top_left_uses_no_neighbour_above_fallback() {
    assert_cardinal_top_left_fallback(IntraCardinalDirection::Vertical, 127);
}

#[test]
fn cardinal_horizontal_top_left_uses_no_neighbour_left_fallback() {
    assert_cardinal_top_left_fallback(IntraCardinalDirection::Horizontal, 129);
}

#[test]
fn cardinal_horizontal_follow_chroma_top_left_uses_no_neighbour_left_fallback() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_chroma_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut ws,
            all_zero_luma_block().view(&[]),
            PlaneId::U,
            0,
            0,
            2,
            2,
            0,
            SupportedChromaMode::HorizontalFollow,
            None,
            0,
            0,
            false,
            IntraEdgeAvailability {
                above: false,
                left: false,
            },
            BitDepth::Eight,
        )
    })
    .unwrap();

    for row in 0..4 {
        for col in 0..4 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::U, col, row).unwrap(),
                129,
                "top-left H-follow chroma sample ({col},{row}) must use the no-neighbour left fallback",
            );
        }
    }
}

#[test]
fn d45_follow_chroma_top_left_uses_no_neighbour_above_fallback() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_chroma_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut ws,
            all_zero_luma_block().view(&[]),
            PlaneId::U,
            0,
            0,
            2,
            2,
            0,
            SupportedChromaMode::D45Follow,
            None,
            0,
            0,
            false,
            IntraEdgeAvailability {
                above: false,
                left: false,
            },
            BitDepth::Eight,
        )
    })
    .unwrap();

    for row in 0..4 {
        for col in 0..4 {
            assert_eq!(ws.reconstructed_sample(PlaneId::U, col, row).unwrap(), 127,);
        }
    }
}

#[test]
fn d113_chroma_top_left_uses_no_neighbour_middle_edges() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_chroma_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut ws,
            all_zero_luma_block().view(&[]),
            PlaneId::U,
            0,
            0,
            2,
            2,
            0,
            SupportedChromaMode::D113,
            None,
            0,
            0,
            false,
            IntraEdgeAvailability {
                above: false,
                left: false,
            },
            BitDepth::Eight,
        )
    })
    .unwrap();

    let actual: Vec<u8> = (0..4)
        .flat_map(|row| (0..4).map(move |col| (row, col)))
        .map(|(row, col)| ws.reconstructed_sample(PlaneId::U, col, row).unwrap())
        .collect();
    assert_eq!(
        actual,
        [
            127, 127, 127, 127, 128, 127, 127, 127, 128, 127, 127, 127, 129, 128, 127, 127
        ],
    );
}

fn assert_cardinal_top_left_fallback(direction: IntraCardinalDirection, expected: u8) {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_cardinal_neighbour_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            direction,
            PlaneId::Y,
            0,
            0,
            2,
            2,
            0,
            false,
            None,
            None,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for row in 0..4 {
        for col in 0..4 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, col, row).unwrap(),
                expected
            );
        }
    }
}

/// Reference §7.13.2.2 Paeth sample (independent of the splot-recon primitive):
/// pick whichever of `left` / `above` / `top_left` is closest to
/// `above + left - top_left`, ties favouring left then above.
fn ref_paeth(left: i32, above: i32, top_left: i32) -> u8 {
    let base = above + left - top_left;
    let p_left = (base - left).abs();
    let p_top = (base - above).abs();
    let p_top_left = (base - top_left).abs();
    let v = if p_left <= p_top && p_left <= p_top_left {
        left
    } else if p_top <= p_top_left {
        above
    } else {
        top_left
    };
    u8::try_from(v).unwrap()
}

/// §7.13.2.2: Paeth over 8x16 with asymmetric edges and a distinct diagonal
/// corner checks stride, orientation and corner selection against ref_paeth.
#[test]
fn rect_paeth_8x16_uses_above_left_and_distinct_corner() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    let above: Vec<u8> = (0..8).map(|j| 30 + 7 * j as u8).collect();
    let above_block: Vec<u8> = (0..4).flat_map(|_| above.iter().copied()).collect();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        16,
        12,
        IntraRectBlockSize::new(3, 2).unwrap(),
        &above_block,
    )
    .unwrap();

    let corner: u8 = 200;
    let left: Vec<u8> = (0..16).map(|i| 40 + 5 * i as u8).collect();
    let mut left_block = vec![0u8; 4 * 32];
    for col in 0..4 {
        left_block[15 * 4 + col] = corner;
        for (i, &v) in left.iter().enumerate() {
            left_block[(16 + i) * 4 + col] = v;
        }
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        12,
        0,
        IntraRectBlockSize::new(2, 5).unwrap(),
        &left_block,
    )
    .unwrap();

    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 15, 15).unwrap(), corner);
    assert_eq!(
        ws.reconstructed_sample(PlaneId::Y, 16, 15).unwrap(),
        above[0]
    );
    assert_eq!(
        ws.reconstructed_sample(PlaneId::Y, 15, 16).unwrap(),
        left[0]
    );

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_luma_paeth_neighbour_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut ws,
            all_zero_luma_block().view(&[]),
            PlaneId::Y,
            16,
            16,
            3, // log2_width = 3 -> 8
            4, // log2_height = 4 -> 16
            0,
            false,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for (i, &left_i) in left.iter().enumerate() {
        for (j, &above_j) in above.iter().enumerate() {
            let want = ref_paeth(i32::from(left_i), i32::from(above_j), i32::from(corner));
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 16 + j, 16 + i).unwrap(),
                want,
                "PAETH 8x16 sample (col {j}, row {i}) must be Paeth(left[{i}], above[{j}], corner)"
            );
        }
    }
}

/// §7.13.2.1: at the frame top, Paeth synthesizes above and corner from
/// `left[0]`, yielding `ref_paeth(left[i], left[0], left[0])` over 8x16.
/// Matches AVM `av2_build_intra_predictors_high`: when `n_top_px==0`,
/// `above_row[i]=above_row[-1]=left_ref[0]`. The left column varies.
#[test]
fn rect_paeth_8x16_top_edge_synthesizes_above_from_left() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    let left: Vec<u8> = (0..16).map(|i| 40 + 5 * i as u8).collect();
    lay_left_col(&mut ws, 15, 4, &left);
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 15, 0).unwrap(), left[0]);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_luma_paeth_neighbour_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut ws,
            all_zero_luma_block().view(&[]),
            PlaneId::Y,
            16,
            0,
            3, // log2_width = 3 -> 8
            4, // log2_height = 4 -> 16
            0,
            false,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    for (i, &left_i) in left.iter().enumerate() {
        let want = ref_paeth(i32::from(left_i), i32::from(left[0]), i32::from(left[0]));
        for j in 0..8 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 16 + j, i).unwrap(),
                want,
                "top-edge PAETH sample (col {j}, row {i}) must be Paeth(left[{i}], left[0], left[0])"
            );
        }
    }
}

/// §7.13.2.2 / §7.14.3: Paeth over 8x16 with asymmetric edges, corner and
/// ADST_ADST coefficients must equal Clip1(prediction + inverse transform).
/// Expected prediction uses independent ref_paeth; residual application uses
/// reconstruct_general_intra_coeff_block_rect_with_prediction_into.
#[test]
fn rect_paeth_8x16_adds_residual_onto_the_paeth_prediction() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    let above: Vec<u8> = (0..8).map(|j| 30 + 7 * j as u8).collect();
    let above_block: Vec<u8> = (0..4).flat_map(|_| above.iter().copied()).collect();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        16,
        12,
        IntraRectBlockSize::new(3, 2).unwrap(),
        &above_block,
    )
    .unwrap();

    let corner: u8 = 200;
    let left: Vec<u8> = (0..16).map(|i| 40 + 5 * i as u8).collect();
    let mut left_block = vec![0u8; 4 * 32];
    for col in 0..4 {
        left_block[15 * 4 + col] = corner;
        for (i, &v) in left.iter().enumerate() {
            left_block[(16 + i) * 4 + col] = v;
        }
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        12,
        0,
        IntraRectBlockSize::new(2, 5).unwrap(),
        &left_block,
    )
    .unwrap();

    let mut paeth_pred = vec![0u8; 8 * 16];
    for (i, &left_i) in left.iter().enumerate() {
        for (j, &above_j) in above.iter().enumerate() {
            paeth_pred[i * 8 + j] =
                ref_paeth(i32::from(left_i), i32::from(above_j), i32::from(corner));
        }
    }

    let mut quant = vec![0i32; 128];
    quant[0] = -96;
    quant[1] = 41;
    quant[8] = -23;
    quant[9] = 12;
    let block = LumaCoeffBlock {
        eob: 10,
        scan_order: false,
        #[cfg(feature = "block-evidence")]
        coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
        quant_start: 0,
        quant_len: quant.len() as u16,
        zero_tail: 0,
        intra_ist: None,
        cctx_type: None,
        plane_tx_type: 3, // ADST_ADST
        use_tcq: true,
        lossless: false,
    };

    let mut want = Vec::new();
    reconstruct_general_intra_coeff_block_rect_with_prediction_into(
        block.view(&quant),
        &paeth_pred,
        &mut want,
        149,
        PlaneId::Y,
        3,
        4,
        true,
        None,
        None,
        BitDepth::Eight,
    )
    .unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_luma_paeth_neighbour_block_into(
            backend,
            &mut crate::pipeline::general_intra::GeneralIntraReconScratch::default(),
            &mut ws,
            block.view(&quant),
            PlaneId::Y,
            16,
            16,
            3,
            4,
            149,
            true,
            IntraEdgeAvailability::all(),
        )
    })
    .unwrap();

    let mut differs_from_prediction = false;
    for i in 0..16 {
        for j in 0..8 {
            let got = ws.reconstructed_sample(PlaneId::Y, 16 + j, 16 + i).unwrap();
            assert_eq!(
                got,
                want[i * 8 + j],
                "PAETH+residual 8x16 sample (col {j}, row {i}) must be Clip1(paethPred + residual)"
            );
            if u32::from(got) != u32::from(paeth_pred[i * 8 + j]) {
                differs_from_prediction = true;
            }
        }
    }
    assert!(
        differs_from_prediction,
        "the residual must actually move samples off the bare Paeth prediction"
    );
}

/// End-to-end §7.13.2.9 useIBP — an 8x8 zone-1 `pAngle=45` `all_zero` leaf at
/// (8, 8) with a real, non-flat above row, left column, and a distinct corner,
/// the §7.13.2.7 edge filter a no-op (`OneSidedEdgeFilter::default()` on both
/// edges), `num4_far == 0`. The output is the §7.13.2.8 primary (zone-1 above)
/// blended with the secondary (`secondAngle = 225`, zone-3 left) per §7.13.2.9.
/// The expected 8x8 samples are computed offline from the VERBATIM AVM IDIF
/// primary + secondary predictors and the §7.13.2.9 weights/blend (asymmetric
/// above/left values, so a primary<->secondary swap, a missing transpose, or a
/// wrong secondAngle changes the pinned bytes). This exercises the whole IBP
/// reconstructor end to end, since no mission-stream leaf reaches it (the decode-order
/// cascade is config-blocked; see the recon-region tests).
///
/// Neighbour layout: above row `y=7` over `x[8,16)` is `100+i` (laid via an 8x4
/// block at `(8,4)`); left column `x=7` is `corner(7,7)=200` then `50+2i` over
/// `y[8,16)` (laid via a 4x16 block at `(4,0)`).
#[test]
fn one_sided_ibp_8x8_p45_blends_primary_and_secondary_bit_exact() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let above_in: Vec<u8> = (0..8).map(|i| 100 + i as u8).collect();
    let above_block: Vec<u8> = (0..4).flat_map(|_| above_in.iter().copied()).collect();
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        8,
        4,
        IntraRectBlockSize::new(3, 2).unwrap(),
        &above_block,
    )
    .unwrap();
    let corner: u8 = 200;
    let left_in: Vec<u8> = (0..8).map(|i| 50 + 2 * i as u8).collect();
    let mut left_block = vec![1u8; 4 * 16];
    for col in 0..4 {
        left_block[7 * 4 + col] = corner;
        for (i, &v) in left_in.iter().enumerate() {
            left_block[(8 + i) * 4 + col] = v;
        }
    }
    ws.write_rect_block_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        4,
        0,
        IntraRectBlockSize::new(2, 4).unwrap(),
        &left_block,
    )
    .unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_ibp_luma_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            45, // pAngle (zone-1)
            8,
            8,
            3, // log2_width = 3 -> 8
            3, // log2_height = 3 -> 8
            0, // qindex (unused for all_zero)
            0, // primary_num4_far (above-right clamps to above_in[7])
            OneSidedEdgeFilter::default(),
            IbpSecondary {
                second_angle: 225,
                edge_filter: OneSidedEdgeFilter::default(),
                num4_far: 0, // below-left clamps to left_in[7]
            },
            IntraEdgeAvailability::all(),
            false,
            None,
        )
    })
    .unwrap();

    #[rustfmt::skip]
    let expected: [u8; 64] = [
        77, 86, 91, 95, 98, 100, 102, 102,
        70, 80, 86, 90, 94,  96,  98,  99,
        68, 76, 83, 87, 91,  93,  94,  95,
        67, 75, 81, 86, 88,  90,  91,  93,
        67, 75, 80, 83, 86,  88,  89,  91,
        68, 75, 78, 81, 83,  86,  87,  89,
        69, 73, 77, 80, 82,  84,  86,  87,
        69, 73, 76, 78, 80,  82,  84,  86,
    ];
    for row in 0..8 {
        for col in 0..8 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 8 + col, 8 + row)
                    .unwrap(),
                expected[row * 8 + col],
                "IBP 8x8 p45 sample (col {col}, row {row}) must match the AVM blend"
            );
        }
    }
}

#[test]
fn one_sided_ibp_p203_synthesizes_missing_left_edge_from_above() {
    let mut ws =
        new_general_intra_workspace::<u8>(64, 64, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
    let above: Vec<u8> = (0..16).map(|i| 80 + 4 * i as u8).collect();
    lay_above_row(&mut ws, 7, 4, &above);

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_ibp_luma_block_into(
            backend,
            &mut ws,
            all_zero_luma_block().view(&[]),
            203,
            0,
            8,
            3,
            3,
            0,
            0,
            OneSidedEdgeFilter::default(),
            IbpSecondary {
                second_angle: 23,
                edge_filter: OneSidedEdgeFilter::default(),
                num4_far: 2,
            },
            IntraEdgeAvailability {
                above: true,
                left: false,
            },
            false,
            None,
        )
    })
    .unwrap();

    let mut actual = Vec::with_capacity(64);
    for row in 0..8 {
        for col in 0..8 {
            actual.push(ws.reconstructed_sample(PlaneId::Y, col, 8 + row).unwrap());
        }
    }
    #[rustfmt::skip]
    let expected = [
        83, 86, 90, 94, 98, 102, 105, 109,
        83, 87, 90, 94, 98, 102, 106, 109,
        84, 87, 91, 95, 99, 102, 106, 110,
        84, 87, 91, 95, 99, 102, 104, 106,
        84, 88, 91, 94, 96,  99, 101, 103,
        84, 87, 90, 92, 95,  96,  98, 100,
        83, 86, 88, 91, 93,  95,  96,  98,
        83, 85, 88, 89, 91,  93,  95,  96,
    ];
    assert_eq!(actual, expected);
}

#[test]
fn one_sided_ibp_p45_synthesizes_both_missing_edges() {
    let mut workspace =
        new_general_intra_workspace::<u8>(16, 16, BitDepth::Eight, PixelFormat::Yuv420).unwrap();

    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_one_sided_ibp_luma_block_into(
            backend,
            &mut workspace,
            all_zero_luma_block().view(&[]),
            45,
            0,
            0,
            3,
            2,
            0,
            0,
            OneSidedEdgeFilter::default(),
            IbpSecondary {
                second_angle: 225,
                edge_filter: OneSidedEdgeFilter::default(),
                num4_far: 0,
            },
            IntraEdgeAvailability {
                above: false,
                left: false,
            },
            false,
            None,
        )
    })
    .unwrap();

    let actual: Vec<_> = (0..4)
        .flat_map(|row| {
            (0..8).map({
                let workspace = &workspace;
                move |col| {
                    workspace
                        .reconstructed_sample(PlaneId::Y, col, row)
                        .unwrap()
                }
            })
        })
        .collect();
    assert_eq!(
        actual,
        [
            128, 128, 128, 127, 127, 127, 127, 127, 128, 128, 128, 128, 128, 128, 127, 127, 129,
            128, 128, 128, 128, 128, 128, 128, 129, 128, 128, 128, 128, 128, 128, 128,
        ]
    );
}
