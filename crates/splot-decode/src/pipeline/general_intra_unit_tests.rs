// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{
    CflMultiDirection, CflParams, CoeffOrdinaryBranchError, CoeffOrdinaryPassError,
    CoeffQuantPassError, CoeffQuantStateWriteError, FrameCdfSubset, GeneralIntraChromaBlockMode,
    GeneralIntraLumaBlockMode, IntraJointMode, MrlSelection, SupportedChromaMode, TileCdfSelector,
};
use crate::{DecodeDiagnosticDetails, DecodeDiagnosticReport, DecodeSourceIssueKind};
use splot_core::symbol::SymbolDecoder;
use splot_recon::BitDepth;

const FULL_SB_N4_LUMA: usize = 16;

fn assert_malformed(err: &DecodeError, section: &str, offset: ByteOffset, needle: &str) {
    assert!(matches!(
        err,
        DecodeError::MalformedSource { issue }
            if issue.kind() == DecodeSourceIssueKind::TilePayloadParseError
                && issue.rule_id().is_none()
                && issue.spec_section() == Some(section)
                && issue.offset() == Some(offset)
                && issue.message().contains(needle)
    ));
    let report = DecodeDiagnosticReport::from_decode_error(err).expect("diagnostic report");
    assert_eq!(report.diagnostic.spec_section, Some(section));
    assert!(matches!(
        report.details,
        DecodeDiagnosticDetails::MalformedSource(_)
    ));
}

fn assert_header_state(err: &DecodeError, expected: &crate::DecodeHeaderStateError) {
    assert!(matches!(err, DecodeError::HeaderState { source } if source == expected));
    assert!(DecodeDiagnosticReport::from_decode_error(err).is_none());
}

fn cdf_trace_err(sel: TileCdfSelector, zero_first: bool) -> BlockSymbolTraceReadError {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    if zero_first {
        tile.with_row_mut(sel, |row| row[0] = 0).unwrap();
    }
    let before = tile.clone();
    let mut syms = SymbolDecoder::new(&[0x80]).unwrap();
    let err = tile.read_block_symbol_trace(sel, &mut syms).unwrap_err();
    assert_eq!(tile, before);
    err
}

#[test]
fn general_intra_mode_error_taxonomy() {
    let (off, src_off) = (ByteOffset::new(42), ByteOffset::new(47));
    assert_malformed(
        &general_intra_block_mode_error(
            GeneralIntraBlockModeError::InvalidUvMode { uv_mode: 13 },
            off,
        ),
        GENERAL_INTRA_MODE_SPEC_SECTION,
        off,
        "out-of-range uv_mode 13",
    );
    assert_header_state(
        &general_intra_block_mode_error(
            GeneralIntraBlockModeError::InvalidCflMhDirection { direction: 3 },
            off,
        ),
        &crate::DecodeHeaderStateError::InvalidGeneralIntraMhccpDirection,
    );
    let eof = || splot_core::Error::UnexpectedEof {
        offset: src_off,
        needed: 1,
    };
    for failure in [
        GeneralIntraBlockModeError::SymbolRead {
            reason: "intra_y_mode_set",
            source: BlockSymbolTraceReadError::Symbol(eof()),
        },
        GeneralIntraBlockModeError::SymbolRead {
            reason: "intra_y_mode_offset",
            source: BlockSymbolTraceReadError::Symbol(eof()),
        },
        GeneralIntraBlockModeError::Literal {
            reason: "intra_y_second_mode",
            source: eof(),
        },
    ] {
        assert_malformed(
            &general_intra_block_mode_error(failure, off),
            GENERAL_INTRA_MODE_SPEC_SECTION,
            off,
            "unexpected end of input at byte 47",
        );
    }
    for source in [
        cdf_trace_err(TileCdfSelector::YModeIndex { ctx: usize::MAX }, false),
        cdf_trace_err(TileCdfSelector::YModeSet, true),
        BlockSymbolTraceReadError::Symbol(splot_core::Error::InvalidSymbolDecoderState {
            offset: ByteOffset::new(48),
            bit_offset: splot_core::span::BitOffset::from_bits(3),
            kind: splot_core::error::SymbolDecoderErrorKind::InvalidArithmeticRange,
        }),
    ] {
        assert_header_state(
            &general_intra_block_mode_error(
                GeneralIntraBlockModeError::SymbolRead {
                    reason: "intra_y_mode_set",
                    source,
                },
                off,
            ),
            &crate::DecodeHeaderStateError::InvalidGeneralIntraModeState,
        );
    }
}

#[test]
fn general_intra_residual_and_palette_error_taxonomy() {
    use crate::DecodeHeaderStateError as H;
    let (off, src_off) = (ByteOffset::new(42), ByteOffset::new(47));
    let eof = || splot_core::Error::UnexpectedEof {
        offset: src_off,
        needed: 1,
    };

    for (failure, section, needle) in [
        (
            GeneralIntraResidualError::PaletteSymbolRead {
                source: BlockSymbolTraceReadError::Symbol(eof()),
            },
            "5.20.8.4",
            "unexpected end of input at byte 47",
        ),
        (
            GeneralIntraResidualError::PaletteLiteral {
                reason: "palette_direction",
                source: eof(),
            },
            "5.20.8.4",
            "unexpected end of input at byte 47",
        ),
        (
            GeneralIntraResidualError::PaletteInvalidIdentityRow,
            "6.19.8.3",
            "invalid on the first row",
        ),
        (
            GeneralIntraResidualError::InvalidTransformPartitionDimensions {
                width: 4,
                height: 1,
            },
            "6.19.6.3",
            "invalid dimensions 4x1",
        ),
        (
            GeneralIntraResidualError::NonZeroStart {
                source:
                    crate::bitstream::tile_payload::CoeffLoopContextError::InvalidPt512EobExtra {
                        eob_pt_extra: 3,
                    },
            },
            "6.19.7.23",
            "",
        ),
        (
            GeneralIntraResidualError::StagedNonZeroPass {
                source: CoeffOrdinaryBranchError::Ordinary(CoeffOrdinaryPassError::Quant(
                    CoeffQuantPassError::ReadQuant(
                        crate::bitstream::tile_payload::CoeffReadQuantError::OverlongGolombPrefix {
                            index: 0,
                        },
                    ),
                )),
            },
            "6.19.7.24",
            "",
        ),
        (
            GeneralIntraResidualError::StagedNonZeroPass {
                source: CoeffOrdinaryBranchError::Ordinary(CoeffOrdinaryPassError::Quant(
                    CoeffQuantPassError::QuantState(
                        CoeffQuantStateWriteError::QuantMagnitudeOutOfRange {
                            index: 0,
                            magnitude: 1 << 20,
                        },
                    ),
                )),
            },
            "6.19.7.23",
            "",
        ),
        (
            GeneralIntraResidualError::TransformPartitionRead {
                source: BlockSymbolTraceReadError::Symbol(splot_core::Error::UnexpectedEof {
                    offset: off,
                    needed: 1,
                }),
            },
            "5.20.6.3",
            "",
        ),
        (
            GeneralIntraResidualError::TransformTypeRead {
                source: BlockSymbolTraceReadError::Symbol(splot_core::Error::UnexpectedEof {
                    offset: off,
                    needed: 1,
                }),
            },
            "5.20.8.2",
            "",
        ),
    ] {
        assert_malformed(
            &general_intra_residual_error(failure, off),
            section,
            off,
            needle,
        );
    }

    for (failure, expected) in [
        (
            GeneralIntraResidualError::PaletteSymbolRead {
                source: cdf_trace_err(TileCdfSelector::IdentityRowY { ctx: usize::MAX }, false),
            },
            H::InvalidGeneralIntraPaletteEntropyState,
        ),
        (
            GeneralIntraResidualError::PaletteSymbolRead {
                source: cdf_trace_err(TileCdfSelector::IdentityRowY { ctx: 0 }, true),
            },
            H::InvalidGeneralIntraPaletteEntropyState,
        ),
        (
            GeneralIntraResidualError::PaletteLiteral {
                reason: "palette_direction",
                source: splot_core::Error::InvalidSymbolDecoderState {
                    offset: ByteOffset::new(48),
                    bit_offset: splot_core::span::BitOffset::from_bits(3),
                    kind: splot_core::error::SymbolDecoderErrorKind::InvalidArithmeticRange,
                },
            },
            H::InvalidGeneralIntraPaletteEntropyState,
        ),
        (
            GeneralIntraResidualError::PaletteColorIndex {
                color_index: 3,
                palette_size: 2,
            },
            H::InvalidGeneralIntraPaletteColorState,
        ),
        (
            GeneralIntraResidualError::QuantLength {
                expected: 64,
                actual: 63,
            },
            H::InvalidGeneralIntraReconstructionState,
        ),
        (
            GeneralIntraResidualError::PredictionLength {
                expected: 64,
                actual: 63,
            },
            H::InvalidGeneralIntraReconstructionState,
        ),
        (
            GeneralIntraResidualError::InvalidReconstructionState { context: "test" },
            H::InvalidGeneralIntraReconstructionState,
        ),
        (
            GeneralIntraResidualError::InvalidDirectionalEdgeState,
            H::InvalidGeneralIntraDirectionalEdgeState,
        ),
        (
            GeneralIntraResidualError::TransformTypeRead {
                source: cdf_trace_err(TileCdfSelector::IdentityRowY { ctx: usize::MAX }, false),
            },
            H::InvalidGeneralIntraCoefficientEntropyState,
        ),
        (
            GeneralIntraResidualError::TransformPartitionGeometry {
                table: "test",
                index: usize::MAX,
            },
            H::InvalidGeneralIntraCoefficientState,
        ),
    ] {
        assert_header_state(&general_intra_residual_error(failure, off), &expected);
    }

    assert_header_state(
        &general_intra_residual_plan_error(ResidualPlanError::InvalidGeometry),
        &H::InvalidBlockGeometry,
    );
    assert!(matches!(
        general_intra_residual_plan_error(ResidualPlanError::Allocation { plane: PlaneId::U }),
        DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: PlaneId::U,
                context: "general-intra residual plan",
            }
        }
    ));

    let alloc_err = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    assert!(matches!(
        general_intra_residual_error(
            GeneralIntraResidualError::NonZeroStart {
                source: crate::bitstream::tile_payload::CoeffLoopContextError::State(
                    crate::bitstream::tile_payload::TileCoeffStateError::Allocation(alloc_err)
                ),
            },
            off,
        ),
        DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: PlaneId::Y,
                context: "general-intra coefficient parse state",
            }
        }
    ));

    let alloc_err = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    assert!(matches!(
        general_intra_residual_error(
            GeneralIntraResidualError::CoeffContextState {
                source: crate::bitstream::tile_payload::TileCoeffStateError::Allocation(alloc_err),
            },
            off,
        ),
        DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: PlaneId::Y,
                context: "general-intra coefficient context state",
            }
        }
    ));
    for failure in [
        crate::bitstream::tile_payload::TileCoeffStateError::EmptyTileDimensions {
            mi_rows: 0,
            mi_cols: 1,
        },
        crate::bitstream::tile_payload::TileCoeffStateError::InvalidAdjustedTransformExtent {
            axis: "width",
            value: 0,
        },
        crate::bitstream::tile_payload::TileCoeffStateError::ArithmeticOverflow {
            operation: "test",
            left: usize::MAX,
            right: 1,
        },
        crate::bitstream::tile_payload::TileCoeffStateError::InvalidPlane { plane: 3 },
        crate::bitstream::tile_payload::TileCoeffStateError::InvalidDcCategory { dc_category: 3 },
        crate::bitstream::tile_payload::TileCoeffStateError::EmptyContextRange { axis: "columns" },
        crate::bitstream::tile_payload::TileCoeffStateError::CoordinateOverflow {
            coordinate: "above",
            base: 1,
            offset: usize::MAX,
        },
        crate::bitstream::tile_payload::TileCoeffStateError::ContextRangeOutOfBounds {
            context: "above",
            start: 2,
            end: 3,
            len: 2,
        },
        crate::bitstream::tile_payload::TileCoeffStateError::TransformCoordinateOutOfBounds {
            row: 4,
            col: 0,
            height: 4,
            width: 4,
        },
        crate::bitstream::tile_payload::TileCoeffStateError::InvalidSubsampling {
            axis: "x",
            value: 2,
        },
    ] {
        assert_header_state(
            &general_intra_residual_error(
                GeneralIntraResidualError::CoeffContextState { source: failure },
                off,
            ),
            &H::InvalidGeneralIntraCoefficientContextState,
        );
    }
    for recon_err in [
        splot_recon::ReconError::InvalidParameter {
            context: "InvalidPlaneTxType",
        },
        splot_recon::ReconError::WorkspaceRectOutOfBounds {
            plane: PlaneId::Y,
            storage: splot_recon::PlaneSize::new(4, 4).unwrap().into(),
            rect: splot_recon::PlaneRect::new(4, 0, 1, 1).unwrap().into(),
        },
    ] {
        assert_header_state(
            &general_intra_residual_error(
                GeneralIntraResidualError::Reconstruct { source: recon_err },
                off,
            ),
            &H::InvalidGeneralIntraReconstructionState,
        );
    }
    for ctx_str in ["general-intra reconstruction test", "intra prediction"] {
        let err = general_intra_residual_error(
            GeneralIntraResidualError::Reconstruct {
                source: splot_recon::ReconError::WorkspaceAllocationFailed {
                    plane: PlaneId::Y,
                    context: ctx_str,
                },
            },
            off,
        );
        assert!(matches!(err, DecodeError::Reconstruction { .. }));
        assert!(DecodeDiagnosticReport::from_decode_error(&err).is_none());
    }
}

#[test]
fn general_intra_recon_command_is_send_and_tx_partition_context_checks_lossless() {
    fn assert_send<T: Send>() {}
    assert_send::<GeneralIntraReconCommand>();
    let bs = BlockSize::new(6).unwrap();
    assert_eq!(
        luma_tx_partition_context(Some(TxMode::Select), bs, false),
        Some(LumaTransformPartitionContext::new(bs))
    );
    assert_eq!(
        luma_tx_partition_context(Some(TxMode::Select), bs, true),
        None
    );
    assert_eq!(
        luma_tx_partition_context(Some(TxMode::Largest), bs, false),
        None
    );
}

fn ctx_bd(r: usize, c: usize, w: usize, h: usize, bd: BitDepth) -> BlockCtx {
    BlockCtx::new(
        BlockRect::new(r, c, w, h),
        TxShape::from_luma_4x4(w, h).unwrap(),
        480,
        270,
        bd,
        splot_core::headers::sequence::ChromaFormatIdc::Yuv420,
    )
}

fn ctx(r: usize, c: usize, w: usize, h: usize) -> BlockCtx {
    ctx_bd(r, c, w, h, BitDepth::Ten)
}

fn luma_mode(y_mode: IntraYMode, angle_delta_y: i8) -> GeneralIntraLumaBlockMode {
    GeneralIntraLumaBlockMode {
        y_mode,
        angle_delta_y,
        intra_joint_mode: IntraJointMode::DC,
        mrl: MrlSelection::Disabled,
        fsc_mode: 0,
        use_dip: 0,
        dip_transpose: 0,
        dip_mode: 0,
        use_dpcm_y: 0,
        dpcm_mode_y: 0,
    }
}

fn dir(p_angle: u16) -> RectLumaPlan {
    RectLumaPlan::Directional {
        p_angle,
        mrl: None,
        use_tcq: false,
    }
}

fn dir_mrl(
    p_angle: u16,
    mrl_index: u8,
    above_mrl_index: u8,
    is_sb_boundary: bool,
    secondary_mrl: bool,
) -> RectLumaPlan {
    RectLumaPlan::Directional {
        p_angle,
        mrl: Some(LumaMrlPlan {
            mrl_index,
            above_mrl_index,
            is_sb_boundary,
            secondary_mrl,
        }),
        use_tcq: false,
    }
}

#[test]
fn luma_planners_cover_directional_smooth_paeth_dip_and_mrl() {
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        let b = ctx_bd(0, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, bd);
        for m in [
            IntraYMode::Vertical,
            IntraYMode::Horizontal,
            IntraYMode::D45,
            IntraYMode::D67,
            IntraYMode::D113,
            IntraYMode::D135,
            IntraYMode::D157,
            IntraYMode::D203,
            IntraYMode::Smooth,
        ] {
            assert!(
                rect_luma_plan(
                    &GeneralIntraBlockModes::luma_only(luma_mode(m, 0)),
                    &b,
                    false,
                    FULL_SB_N4_LUMA
                )
                .is_ok()
            );
        }
    }

    for b in [
        ctx_bd(0, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, BitDepth::Eight),
        ctx(0, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA),
        ctx_bd(0, 0, 4, 4, BitDepth::Eight),
        ctx_bd(FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, 4, 4, BitDepth::Ten),
    ] {
        for m in [
            IntraYMode::Vertical,
            IntraYMode::Horizontal,
            IntraYMode::D45,
            IntraYMode::D67,
            IntraYMode::D113,
            IntraYMode::D135,
            IntraYMode::D157,
            IntraYMode::D203,
        ] {
            for delta in [-3, 0, 2] {
                assert!(
                    rect_luma_plan(
                        &GeneralIntraBlockModes::luma_only(luma_mode(m, delta)),
                        &b,
                        false,
                        FULL_SB_N4_LUMA,
                    )
                    .is_ok()
                );
            }
        }
    }

    for (mode, delta, block, sb_h4, expected) in [
        (
            IntraYMode::Vertical,
            1,
            ctx_bd(0, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, BitDepth::Eight),
            FULL_SB_N4_LUMA,
            dir(93),
        ),
        (
            IntraYMode::Horizontal,
            -1,
            ctx_bd(0, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, BitDepth::Eight),
            FULL_SB_N4_LUMA,
            dir(177),
        ),
        (
            IntraYMode::D135,
            -1,
            ctx_bd(0, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, BitDepth::Eight),
            FULL_SB_N4_LUMA,
            dir(132),
        ),
        (
            IntraYMode::D135,
            1,
            ctx_bd(0, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, BitDepth::Eight),
            FULL_SB_N4_LUMA,
            dir(138),
        ),
        (
            IntraYMode::D45,
            0,
            ctx(8, 479, 1, 2),
            FULL_SB_N4_LUMA,
            dir(225),
        ),
        (
            IntraYMode::Vertical,
            0,
            ctx(FULL_SB_N4_LUMA, 256, 32, FULL_SB_N4_LUMA),
            FULL_SB_N4_LUMA,
            dir(90),
        ),
        (
            IntraYMode::Vertical,
            0,
            ctx(0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA),
            FULL_SB_N4_LUMA,
            dir(90),
        ),
        (
            IntraYMode::Horizontal,
            0,
            ctx(80, 0, FULL_SB_N4_LUMA, FULL_SB_N4_LUMA),
            FULL_SB_N4_LUMA,
            dir(180),
        ),
        (
            IntraYMode::Vertical,
            0,
            ctx(24, 204, 1, 2),
            FULL_SB_N4_LUMA,
            dir(90),
        ),
        (
            IntraYMode::Vertical,
            0,
            ctx(0, 0, 4, FULL_SB_N4_LUMA),
            FULL_SB_N4_LUMA,
            dir(90),
        ),
        (
            IntraYMode::Horizontal,
            0,
            ctx(0, 0, FULL_SB_N4_LUMA, 4),
            FULL_SB_N4_LUMA,
            dir(180),
        ),
        (
            IntraYMode::D67,
            3,
            ctx(28, 216, 2, 4),
            FULL_SB_N4_LUMA,
            dir(76),
        ),
        (
            IntraYMode::Horizontal,
            2,
            ctx(0, 264, 8, 4),
            FULL_SB_N4_LUMA,
            dir(186),
        ),
        (
            IntraYMode::Horizontal,
            1,
            ctx(80, 0, FULL_SB_N4_LUMA, 4),
            FULL_SB_N4_LUMA,
            dir(183),
        ),
        (
            IntraYMode::D203,
            0,
            ctx(46, 0, 4, 2),
            FULL_SB_N4_LUMA,
            dir(203),
        ),
        (
            IntraYMode::D157,
            -2,
            ctx(26, 204, 1, 2),
            FULL_SB_N4_LUMA,
            dir(151),
        ),
        (
            IntraYMode::D67,
            -2,
            ctx(8, 336, FULL_SB_N4_LUMA, 8),
            FULL_SB_N4_LUMA,
            dir(61),
        ),
        (
            IntraYMode::D135,
            -3,
            ctx(FULL_SB_N4_LUMA, 320, 8, FULL_SB_N4_LUMA),
            FULL_SB_N4_LUMA,
            dir(126),
        ),
        (
            IntraYMode::Vertical,
            1,
            ctx(4, 0, 8, 4),
            FULL_SB_N4_LUMA,
            dir(93),
        ),
        (
            IntraYMode::D157,
            0,
            ctx(0, 4, 2, 1),
            FULL_SB_N4_LUMA,
            dir(157),
        ),
        (IntraYMode::D67, -1, ctx(128, 0, 32, 32), 32, dir(64)),
    ] {
        assert_eq!(
            rect_luma_plan(
                &GeneralIntraBlockModes::luma_only(luma_mode(mode, delta)),
                &block,
                false,
                sb_h4,
            ),
            Ok(expected),
            "{mode:?} delta={delta}"
        );
    }

    for (y_mode, smooth) in [
        (
            IntraYMode::SmoothVertical,
            splot_recon::IntraSmoothMode::SmoothVertical,
        ),
        (IntraYMode::Smooth, splot_recon::IntraSmoothMode::Smooth),
        (
            IntraYMode::SmoothHorizontal,
            splot_recon::IntraSmoothMode::SmoothHorizontal,
        ),
    ] {
        assert_eq!(
            rect_luma_plan(
                &GeneralIntraBlockModes::luma_only(luma_mode(y_mode, 0)),
                &ctx(0, 0, 4, 4),
                false,
                16
            ),
            Ok(RectLumaPlan::Smooth {
                mode: smooth,
                use_tcq: false
            })
        );
    }
    assert_eq!(
        rect_luma_plan(
            &GeneralIntraBlockModes::luma_only(luma_mode(IntraYMode::Paeth, 0)),
            &ctx(0, 0, 4, 4),
            false,
            16
        ),
        Ok(RectLumaPlan::Paeth { use_tcq: false })
    );
    for (mode, angle) in [
        (IntraYMode::D45, 45u16),
        (IntraYMode::D157, 157),
        (IntraYMode::D203, 203),
    ] {
        assert_eq!(
            rect_luma_plan(
                &GeneralIntraBlockModes::luma_only(luma_mode(mode, 0)),
                &ctx(0, 0, 4, 4),
                false,
                16
            ),
            Ok(dir(angle))
        );
    }

    let dip = GeneralIntraBlockModes::luma_only(GeneralIntraLumaBlockMode {
        use_dip: 1,
        dip_transpose: 1,
        dip_mode: 2,
        ..luma_mode(IntraYMode::Dc, 0)
    });
    assert_eq!(
        rect_luma_plan(&dip, &ctx(0, 10, 2, 4), true, 16),
        Ok(RectLumaPlan::Dip {
            mode: 2,
            transpose: true,
            use_tcq: true
        })
    );

    for (y_mode, delta, idx, sec, block, expected) in [
        (
            IntraYMode::D135,
            0,
            3,
            Some(0),
            ctx(20, 216, 1, 4),
            dir_mrl(135, 3, 3, false, false),
        ),
        (
            IntraYMode::Vertical,
            0,
            3,
            Some(1),
            ctx(16, 264, 4, 4),
            dir_mrl(90, 3, 3, false, true),
        ),
        (
            IntraYMode::D45,
            -2,
            1,
            Some(0),
            ctx(32, 216, 4, 4),
            dir_mrl(40, 1, 0, true, false),
        ),
        (
            IntraYMode::D157,
            3,
            1,
            Some(0),
            ctx(26, 222, 2, 2),
            dir_mrl(167, 1, 1, false, false),
        ),
        (
            IntraYMode::D113,
            -1,
            2,
            Some(1),
            ctx(0, 316, 4, 8),
            dir_mrl(109, 2, 0, true, true),
        ),
        (
            IntraYMode::Vertical,
            0,
            1,
            Some(0),
            ctx(4, 0, 1, 4),
            dir_mrl(91, 1, 1, false, false),
        ),
        (
            IntraYMode::D67,
            -1,
            3,
            Some(0),
            ctx(0, 8, 8, 2),
            dir_mrl(64, 3, 0, true, false),
        ),
        (
            IntraYMode::D67,
            0,
            2,
            Some(0),
            ctx(22, 313, 2, 8),
            dir_mrl(246, 2, 2, false, false),
        ),
        (
            IntraYMode::Vertical,
            0,
            3,
            Some(0),
            ctx(0, 0, 4, 4),
            dir_mrl(90, 3, 0, true, false),
        ),
        (
            IntraYMode::Horizontal,
            0,
            3,
            Some(0),
            ctx(0, 0, 4, 4),
            dir_mrl(180, 3, 0, true, false),
        ),
        (
            IntraYMode::D45,
            0,
            3,
            Some(0),
            ctx(0, 0, 4, 4),
            dir_mrl(45, 3, 0, true, false),
        ),
        (
            IntraYMode::D135,
            0,
            3,
            Some(0),
            ctx(0, 0, 4, 4),
            dir_mrl(135, 3, 0, true, false),
        ),
        (
            IntraYMode::D203,
            0,
            3,
            Some(0),
            ctx(0, 0, 4, 4),
            dir_mrl(203, 3, 0, true, false),
        ),
    ] {
        let mrl = MrlSelection::from_symbols(idx, sec).unwrap();
        let modes = GeneralIntraBlockModes::luma_only(GeneralIntraLumaBlockMode {
            mrl,
            ..luma_mode(y_mode, delta)
        });
        assert_eq!(
            rect_luma_plan(&modes, &block, false, 32),
            Ok(expected),
            "{y_mode:?} idx={idx}"
        );
    }
}

#[test]
fn chroma_planners_cover_all_modes_cfl_dpcm_and_angle_follow() {
    let plan_chroma_mode = |mode: SupportedChromaMode, delta: i8, dpcm| {
        let chroma = GeneralIntraChromaBlockMode::Prediction {
            mode,
            coeff_uv_mode: IntraYMode::Vertical.value() as u8,
            dpcm,
        };
        chroma_plan_for_parts(chroma, IntraYMode::Vertical, delta, 0, 16)
    };
    for mode in [
        SupportedChromaMode::Dc,
        SupportedChromaMode::Smooth,
        SupportedChromaMode::D135Follow,
        SupportedChromaMode::D113Follow,
        SupportedChromaMode::D157Follow,
        SupportedChromaMode::VerticalFollow,
        SupportedChromaMode::Vertical,
        SupportedChromaMode::HorizontalFollow,
        SupportedChromaMode::Horizontal,
        SupportedChromaMode::D45Follow,
        SupportedChromaMode::D67Follow,
        SupportedChromaMode::D45,
        SupportedChromaMode::D67,
        SupportedChromaMode::D135,
        SupportedChromaMode::D113,
        SupportedChromaMode::D203Follow,
        SupportedChromaMode::D203,
        SupportedChromaMode::D157,
        SupportedChromaMode::Paeth,
        SupportedChromaMode::SmoothVertical,
        SupportedChromaMode::SmoothHorizontal,
    ] {
        let planned = match plan_chroma_mode(mode, 0, None) {
            RectChromaPlan::Mode(p, None)
            | RectChromaPlan::Directional {
                mode: p,
                angle_delta_uv: 0,
                dpcm: None,
            } => Some(p),
            _ => None,
        };
        assert_eq!(planned, Some(mode));
    }

    let luma = luma_mode(IntraYMode::Horizontal, -2);
    let pred = GeneralIntraChromaBlockMode::Prediction {
        mode: SupportedChromaMode::HorizontalFollow,
        coeff_uv_mode: IntraYMode::Horizontal.value() as u8,
        dpcm: None,
    };
    let exp_pred = RectChromaPlan::Directional {
        mode: SupportedChromaMode::HorizontalFollow,
        angle_delta_uv: -2,
        dpcm: None,
    };
    assert_eq!(
        chroma_plan_for_parts(pred, luma.y_mode, luma.angle_delta_y, 1, 32),
        exp_pred
    );
    assert_eq!(
        rect_chroma_plan(
            &GeneralIntraBlockModes::from_luma_chroma_palette(luma, pred, None),
            1,
            32
        ),
        Some(exp_pred)
    );
    assert_eq!(
        rect_chroma_plan(&GeneralIntraBlockModes::luma_only(luma), 1, 32),
        None
    );

    for params in [
        CflParams::Explicit {
            alpha_u: 3,
            alpha_v: -4,
        },
        CflParams::DerivedAlpha,
        CflParams::Multi {
            direction: CflMultiDirection::Direct,
        },
        CflParams::Multi {
            direction: CflMultiDirection::Above,
        },
        CflParams::Multi {
            direction: CflMultiDirection::Left,
        },
    ] {
        let chroma = GeneralIntraChromaBlockMode::Cfl(params);
        let expected = RectChromaPlan::Cfl {
            params,
            cfl_ds_filter_index: 1,
            sb_mib: 32,
        };
        assert_eq!(
            chroma_plan_for_parts(chroma, luma.y_mode, luma.angle_delta_y, 1, 32),
            expected
        );
        assert_eq!(
            rect_chroma_plan(
                &GeneralIntraBlockModes::from_luma_chroma_palette(luma, chroma, None),
                1,
                32
            ),
            Some(expected)
        );
    }

    for (mode, delta, dpcm) in [
        (SupportedChromaMode::D135Follow, -3, None),
        (SupportedChromaMode::D113Follow, -1, None),
        (SupportedChromaMode::D157Follow, -1, None),
        (SupportedChromaMode::D135, 0, None),
        (SupportedChromaMode::VerticalFollow, -1, None),
        (SupportedChromaMode::VerticalFollow, 1, None),
        (SupportedChromaMode::Vertical, 0, None),
        (
            SupportedChromaMode::Vertical,
            0,
            Some(splot_recon::DpcmDirection::Vertical),
        ),
        (
            SupportedChromaMode::Horizontal,
            inherited_chroma_angle_delta(IntraYMode::Horizontal.value(), IntraYMode::Horizontal, 2),
            Some(splot_recon::DpcmDirection::Horizontal),
        ),
    ] {
        assert_eq!(
            plan_chroma_mode(mode, delta, dpcm),
            RectChromaPlan::Directional {
                mode,
                angle_delta_uv: delta,
                dpcm
            }
        );
    }
}
