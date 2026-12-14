// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::block_chroma_subsampling;
use super::*;
use crate::bitstream::tile_payload::{
    CoeffLoopContextError, CoeffQuantStateWriteError, CoeffReadQuantError,
    GeneralIntraBlockModeError, GeneralIntraResidualError, encode_symbol_sequence,
    make_test_work_unit,
};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoderConfig};
use splot_core::tables::conversion::TX_HEIGHT;

const BLOCK_16X8: usize = 5;
const BLOCK_16X16: usize = 6;

fn tx_size_for(width: usize, height: usize) -> usize {
    TX_WIDTH
        .iter()
        .zip(TX_HEIGHT.iter())
        .position(|(&w, &h)| w == width as i32 && h == height as i32)
        .expect("tx size")
}

fn eof_err() -> splot_core::Error {
    splot_core::Error::UnexpectedEof {
        offset: ByteOffset::new(0),
        needed: 1,
    }
}

#[test]
fn residual_origins_errors_and_spec_boundaries() {
    let last_mi = (1 << 14) - 1;
    let mut blocks = Vec::new();
    push_inter_residual_block(
        &mut blocks,
        ReconPlaneId::Y,
        last_mi,
        last_mi,
        TX_4X4,
        LumaCoeffBlock::empty(DCT_DCT, false),
    )
    .unwrap();
    assert_eq!((blocks[0].x, blocks[0].y), (65532, 65532));

    assert!(matches!(
        residual_allocation_error(),
        crate::DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: ReconPlaneId::Y,
                context: "inter residual transform-block list",
            }
        }
    ));
    assert!(matches!(
        tx_shape(usize::MAX).unwrap_err(),
        crate::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidInterResidualCoefficientState,
        }
    ));

    let assert_malformed_spec = |err: crate::DecodeError, offset: ByteOffset, spec: &str| {
        assert!(matches!(
            err,
            crate::DecodeError::MalformedSource { issue }
                if issue.offset() == Some(offset) && issue.spec_section() == Some(spec)
        ));
    };

    let pal_eof = GeneralIntraResidualError::PaletteSymbolRead {
        source: BlockSymbolTraceReadError::Symbol(eof_err()),
    };
    assert_malformed_spec(
        residual_plane_read_error(&pal_eof, ByteOffset::new(19)),
        ByteOffset::new(19),
        SPEC_RESIDUAL,
    );

    let tx_eof = GeneralIntraResidualError::TransformTypeRead {
        source: BlockSymbolTraceReadError::Symbol(eof_err()),
    };
    assert_malformed_spec(
        residual_plane_read_error(&tx_eof, ByteOffset::new(29)),
        ByteOffset::new(29),
        SPEC_TRANSFORM_TYPE,
    );

    let pt512 = GeneralIntraResidualError::NonZeroStart {
        source: CoeffLoopContextError::InvalidPt512EobExtra { eob_pt_extra: 3 },
    };
    assert_malformed_spec(
        residual_plane_read_error(&pt512, ByteOffset::new(37)),
        ByteOffset::new(37),
        "6.19.7.23",
    );

    let lossless_eof = GeneralIntraBlockModeError::SymbolRead {
        reason: "lossless_tx_size",
        source: BlockSymbolTraceReadError::Symbol(eof_err()),
    };
    assert_malformed_spec(
        residual_read_error(&lossless_eof, SPEC_TX_SIZE, ByteOffset::new(23)),
        ByteOffset::new(23),
        SPEC_TX_SIZE,
    );

    let golomb = CoeffReadQuantError::OverlongGolombPrefix { index: 0 };
    assert_malformed_spec(
        residual_read_error(&golomb, SPEC_RESIDUAL, ByteOffset::new(41)),
        ByteOffset::new(41),
        "6.19.7.24",
    );

    let mag = CoeffQuantStateWriteError::QuantMagnitudeOutOfRange {
        index: 0,
        magnitude: 1 << 20,
    };
    assert_malformed_spec(
        residual_read_error(&mag, SPEC_RESIDUAL, ByteOffset::new(42)),
        ByteOffset::new(42),
        "6.19.7.23",
    );

    let rq_eof = CoeffReadQuantError::LiteralRead {
        index: 0,
        syntax: "golomb_length",
        source: eof_err(),
    };
    assert_malformed_spec(
        residual_read_error(&rq_eof, SPEC_RESIDUAL, ByteOffset::new(43)),
        ByteOffset::new(43),
        "5.20.7.28",
    );

    let mut dec = SymbolDecoder::new(&[0x80]).unwrap();
    let cdf_err = GeneralIntraResidualError::PaletteSymbolRead {
        source: BlockSymbolTraceReadError::Symbol(dec.read_symbol_u16(&mut [0, 0, 0]).unwrap_err()),
    };
    let dec_state = SymbolDecoder::new(&[]).unwrap().finish().unwrap_err();
    for entropy_err in [&cdf_err as &(dyn std::error::Error + 'static), &dec_state] {
        assert!(matches!(
            residual_read_error(entropy_err, SPEC_RESIDUAL, ByteOffset::new(19)),
            crate::DecodeError::HeaderState {
                source: crate::DecodeHeaderStateError::InvalidInterResidualCoefficientEntropyState,
            }
        ));
    }
    let fallback = GeneralIntraResidualError::TransformPartitionGeometry {
        table: "test",
        index: usize::MAX,
    };
    assert!(matches!(
        residual_read_error(&fallback, SPEC_RESIDUAL, ByteOffset::new(19)),
        crate::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidInterResidualCoefficientState,
        }
    ));
    let mut alloc = Vec::<u8>::new();
    let alloc_err = alloc.try_reserve(usize::MAX).unwrap_err();
    assert!(matches!(
        residual_read_error(&alloc_err, SPEC_RESIDUAL, ByteOffset::new(19)),
        crate::DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: ReconPlaneId::Y,
                context: "inter residual coefficient parse state",
            }
        }
    ));
}

#[test]
fn tx_type_map_chroma_groups_and_plane_geometry() {
    let mut map = InterLumaTxTypeMap::new(9, 4, 8, 8).unwrap();
    map.update(9, 4, tx_size_for(8, 4), V_DCT).unwrap();
    assert_eq!(
        map.chroma_inter_tx_type(9, 4, 4, 2, (true, true), false),
        V_DCT
    );
    assert_eq!(
        map.chroma_inter_tx_type(9, 4, 5, 3, (true, true), false),
        DCT_DCT
    );
    assert_eq!(
        map.chroma_inter_tx_type(9, 4, 5, 3, (true, true), true),
        V_DCT
    );

    let mut m16 = InterLumaTxTypeMap::new(0, 0, 8, 8).unwrap();
    m16.update(0, 0, tx_size_for(32, 16), V_DCT).unwrap();
    assert_eq!(usize::from(m16.values[m16.index(0, 0).unwrap()]), V_DCT);
    assert_eq!(usize::from(m16.values[m16.index(0, 4).unwrap()]), V_DCT);
    assert_eq!(usize::from(m16.values[m16.index(0, 7).unwrap()]), DCT_DCT);

    let (cap, ptr) = (m16.values.capacity(), m16.values.as_ptr());
    m16.reset(4, 8, 4, 4).unwrap();
    assert_eq!(
        m16.chroma_inter_tx_type(4, 8, 4, 8, (false, false), false),
        DCT_DCT
    );
    m16.update(4, 8, TX_4X4, V_DCT).unwrap();
    assert_eq!(
        m16.chroma_inter_tx_type(4, 8, 4, 8, (false, false), false),
        V_DCT
    );
    assert_eq!((m16.values.capacity(), m16.values.as_ptr()), (cap, ptr));

    for (cx, cy, wc, hc, sx, sy, loss, expected) in [
        (0, 0, 1, 2, true, true, false, Some((0, 0))),
        (0, 1, 1, 2, true, true, false, None),
        (0, 0, 2, 2, true, true, false, Some((0, 0))),
        (1, 0, 2, 2, true, true, false, None),
        (0, 1, 2, 2, true, true, false, None),
        (1, 1, 2, 2, true, true, false, None),
        (0, 0, 1, 1, true, true, false, Some((0, 0))),
        (1, 1, 2, 2, false, false, false, Some((1, 1))),
        (0, 1, 1, 2, true, true, true, Some((0, 1))),
    ] {
        assert_eq!(
            chroma_parse_group_start(cx, cy, wc, hc, sx, sy, loss),
            expected
        );
    }

    assert!(inter_luma_tx_records_are_selectable(true, false));
    assert!(!inter_luma_tx_records_are_selectable(true, true));
    assert!(!inter_luma_tx_records_are_selectable(false, false));

    for (fmt, exp) in [
        (ChromaFormatIdc::Yuv420, (1, 1)),
        (ChromaFormatIdc::Yuv422, (1, 0)),
        (ChromaFormatIdc::Yuv444, (0, 0)),
        (ChromaFormatIdc::Monochrome, (1, 1)),
    ] {
        assert_eq!(block_chroma_subsampling(fmt), exp);
    }
    for (size, start, limit, exp) in [
        (8, 0, 18, 8),
        (32, 0, 64, 16),
        (16, 0, 14, 14),
        (32, 16, 18, 18),
        (32, 16, 16, 16),
    ] {
        assert_eq!(luma_chunk_end(size, start, limit), exp);
    }
    for (mi, sub, exp) in [
        (18, false, 18),
        (18, true, 9),
        (14, false, 14),
        (14, true, 7),
        (17, true, 9),
    ] {
        assert_eq!(plane_end4(mi, sub), exp);
    }
}

#[test]
fn lossless_selector_edge_chroma_and_failed_residual_rollback() {
    const FIXTURE: &[u8] = include_bytes!(
        "../../../../../../tests/conformance/vectors/valid/syn-2frame-global-rotzoom-64x64-q80.ivf"
    );
    let offset = ByteOffset::new(0);
    let size_group =
        usize::try_from(splot_core::tables::conversion::SIZE_GROUP[BLOCK_16X8]).unwrap();
    let payload = encode_symbol_sequence(&[(
        TileCdfSelector::LosslessTxSize {
            size_group,
            is_inter: 1,
        },
        1,
    )]);
    let mut work_unit = make_test_work_unit(&payload, CdfUpdateMode::Disabled);
    let mut symbols = SymbolDecoder::with_base_and_config(
        &payload,
        offset,
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();
    assert_eq!(
        inter_residual_tx_size(
            &mut work_unit,
            &mut symbols,
            BlockSize::new(BLOCK_16X8).unwrap(),
            true,
            offset
        )
        .unwrap(),
        tx_size_for(16, 8)
    );
    assert_eq!(symbols.symbol_count(), 1);

    for (edge_payload, expect_eob_zero) in [(&[0xffu8; 16][..], true), (&[][..], false)] {
        let frontier =
            DecodeBlockFrontier::shared_leaf(12, 16, BlockSize::new(BLOCK_16X16).unwrap());
        let mut wu = make_test_work_unit(edge_payload, CdfUpdateMode::Disabled);
        let mut sym = SymbolDecoder::with_base_and_config(
            edge_payload,
            offset,
            SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
        )
        .unwrap();
        let mut coeff_ctx =
            TileCoeffContextState::new_for_tile_chroma(0..14, 0..18, ChromaFormatIdc::Yuv420)
                .unwrap();
        let mut blocks = Vec::new();
        read_inter_residual_chroma_group(
            &mut wu,
            &mut sym,
            &mut coeff_ctx,
            &mut blocks,
            &mut Vec::new(),
            &InterLumaTxTypeMap::new(12, 16, 4, 4).unwrap(),
            &frontier,
            frontier.b_size,
            true,
            true,
            0,
            0,
            Some((14, 18)),
            Some(TX_4X4),
            false,
            TransformToolResidualPolicy::default(),
            offset,
        )
        .unwrap();
        let units: Vec<_> = blocks.iter().map(|b| (b.plane, b.x, b.y)).collect();
        assert_eq!(
            units,
            [(ReconPlaneId::U, 32, 24), (ReconPlaneId::V, 32, 24)]
        );
        if expect_eob_zero {
            assert!(blocks.iter().all(|b| b.coeffs.eob == 0));
        }
    }

    let bad_payload = [0x12, 0x02, 0x00, 0x00, 0x52, 0xb1, 0xc4, 0x0c];
    let (sequence, core, _) =
        super::super::super::tests::parse_inter_core_for_validation(FIXTURE).unwrap();
    let frontier = DecodeBlockFrontier::shared_leaf(0, 0, BlockSize::new(BLOCK_16X16).unwrap());
    let mut wu = make_test_work_unit(&bad_payload, CdfUpdateMode::Disabled);
    let mut sym = SymbolDecoder::with_base_and_config(
        &bad_payload,
        offset,
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();
    let mut coeff_ctx =
        TileCoeffContextState::new_for_tile_chroma(0..16, 0..16, ChromaFormatIdc::Yuv420).unwrap();
    let mut blocks = Vec::new();
    let mut arena = vec![7; 3];
    assert!(
        read_inter_residual(
            &mut wu,
            &mut sym,
            &mut coeff_ctx,
            &mut InterLumaTxTypeMap::default(),
            &mut blocks,
            &mut arena,
            &sequence,
            &core,
            &frontier,
            4,
            4,
            16,
            16,
            false,
            TransformToolResidualPolicy::default(),
            offset,
        )
        .is_err()
    );
    assert!(blocks.is_empty());
    assert_eq!(arena, [7; 3]);
}
