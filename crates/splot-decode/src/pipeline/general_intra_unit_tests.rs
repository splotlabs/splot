// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{
    CflMultiDirection, CflParams, CoeffLoopContextError, CoeffOrdinaryBranchError,
    CoeffOrdinaryPassError, CoeffQuantPassError, CoeffQuantStateWriteError, CoeffReadQuantError,
    FrameCdfSubset, GeneralIntraChromaBlockMode, GeneralIntraLumaBlockMode, IntraJointMode,
    MrlSelection, SupportedChromaMode, TileCdfSelector, TileCoeffStateError,
};
use crate::{DecodeDiagnosticDetails, DecodeDiagnosticReport, DecodeSourceIssueKind};
use splot_core::symbol::SymbolDecoder;
use splot_recon::BitDepth;

const FULL: usize = 16;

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
    let report = DecodeDiagnosticReport::from_decode_error(err).unwrap();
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
    let err = tile
        .read_block_symbol_trace(sel, &mut SymbolDecoder::new(&[0x80]).unwrap())
        .unwrap_err();
    assert_eq!(tile, before);
    err
}

#[test]
fn general_intra_mode_residual_and_palette_error_taxonomy() {
    fn assert_send<T: Send>() {}
    use crate::DecodeHeaderStateError as H;
    use GeneralIntraBlockModeError as M;
    use GeneralIntraResidualError as R;
    let (off, src_off) = (ByteOffset::new(42), ByteOffset::new(47));
    let eof = |o| splot_core::Error::UnexpectedEof {
        offset: o,
        needed: 1,
    };
    let bad_sym = || splot_core::Error::InvalidSymbolDecoderState {
        offset: ByteOffset::new(48),
        bit_offset: splot_core::span::BitOffset::from_bits(3),
        kind: splot_core::error::SymbolDecoderErrorKind::InvalidArithmeticRange,
    };

    assert_malformed(
        &general_intra_block_mode_error(M::InvalidUvMode { uv_mode: 13 }, off),
        GENERAL_INTRA_MODE_SPEC_SECTION,
        off,
        "out-of-range uv_mode 13",
    );
    assert_header_state(
        &general_intra_block_mode_error(M::InvalidCflMhDirection { direction: 3 }, off),
        &H::InvalidGeneralIntraMhccpDirection,
    );
    for f in [
        M::SymbolRead {
            reason: "intra_y_mode_set",
            source: BlockSymbolTraceReadError::Symbol(eof(src_off)),
        },
        M::SymbolRead {
            reason: "intra_y_mode_offset",
            source: BlockSymbolTraceReadError::Symbol(eof(src_off)),
        },
        M::Literal {
            reason: "intra_y_second_mode",
            source: eof(src_off),
        },
    ] {
        assert_malformed(
            &general_intra_block_mode_error(f, off),
            GENERAL_INTRA_MODE_SPEC_SECTION,
            off,
            "unexpected end of input at byte 47",
        );
    }
    for src in [
        cdf_trace_err(TileCdfSelector::YModeIndex { ctx: usize::MAX }, false),
        cdf_trace_err(TileCdfSelector::YModeSet, true),
        BlockSymbolTraceReadError::Symbol(bad_sym()),
    ] {
        assert_header_state(
            &general_intra_block_mode_error(
                M::SymbolRead {
                    reason: "intra_y_mode_set",
                    source: src,
                },
                off,
            ),
            &H::InvalidGeneralIntraModeState,
        );
    }

    for (f, sec, needle) in [
        (
            R::PaletteSymbolRead {
                source: BlockSymbolTraceReadError::Symbol(eof(src_off)),
            },
            "5.20.8.4",
            "unexpected end of input at byte 47",
        ),
        (
            R::PaletteLiteral {
                reason: "palette_direction",
                source: eof(src_off),
            },
            "5.20.8.4",
            "unexpected end of input at byte 47",
        ),
        (
            R::PaletteInvalidIdentityRow,
            "6.19.8.3",
            "invalid on the first row",
        ),
        (
            R::InvalidTransformPartitionDimensions {
                width: 4,
                height: 1,
            },
            "6.19.6.3",
            "invalid dimensions 4x1",
        ),
        (
            R::NonZeroStart {
                source: CoeffLoopContextError::InvalidPt512EobExtra { eob_pt_extra: 3 },
            },
            "6.19.7.23",
            "",
        ),
        (
            R::StagedNonZeroPass {
                source: CoeffOrdinaryBranchError::Ordinary(CoeffOrdinaryPassError::Quant(
                    CoeffQuantPassError::ReadQuant(CoeffReadQuantError::OverlongGolombPrefix {
                        index: 0,
                    }),
                )),
            },
            "6.19.7.24",
            "",
        ),
        (
            R::StagedNonZeroPass {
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
            R::TransformPartitionRead {
                source: BlockSymbolTraceReadError::Symbol(eof(off)),
            },
            "5.20.6.3",
            "",
        ),
        (
            R::TransformTypeRead {
                source: BlockSymbolTraceReadError::Symbol(eof(off)),
            },
            "5.20.8.2",
            "",
        ),
    ] {
        assert_malformed(&general_intra_residual_error(f, off), sec, off, needle);
    }

    for (f, exp) in [
        (
            R::PaletteSymbolRead {
                source: cdf_trace_err(TileCdfSelector::IdentityRowY { ctx: usize::MAX }, false),
            },
            H::InvalidGeneralIntraPaletteEntropyState,
        ),
        (
            R::PaletteSymbolRead {
                source: cdf_trace_err(TileCdfSelector::IdentityRowY { ctx: 0 }, true),
            },
            H::InvalidGeneralIntraPaletteEntropyState,
        ),
        (
            R::PaletteLiteral {
                reason: "palette_direction",
                source: bad_sym(),
            },
            H::InvalidGeneralIntraPaletteEntropyState,
        ),
        (
            R::PaletteColorIndex {
                color_index: 3,
                palette_size: 2,
            },
            H::InvalidGeneralIntraPaletteColorState,
        ),
        (
            R::QuantLength {
                expected: 64,
                actual: 63,
            },
            H::InvalidGeneralIntraReconstructionState,
        ),
        (
            R::PredictionLength {
                expected: 64,
                actual: 63,
            },
            H::InvalidGeneralIntraReconstructionState,
        ),
        (
            R::InvalidReconstructionState { context: "test" },
            H::InvalidGeneralIntraReconstructionState,
        ),
        (
            R::InvalidDirectionalEdgeState,
            H::InvalidGeneralIntraDirectionalEdgeState,
        ),
        (
            R::TransformTypeRead {
                source: cdf_trace_err(TileCdfSelector::IdentityRowY { ctx: usize::MAX }, false),
            },
            H::InvalidGeneralIntraCoefficientEntropyState,
        ),
        (
            R::TransformPartitionGeometry {
                table: "test",
                index: usize::MAX,
            },
            H::InvalidGeneralIntraCoefficientState,
        ),
        (
            R::Reconstruct {
                source: splot_recon::ReconError::InvalidParameter {
                    context: "InvalidPlaneTxType",
                },
            },
            H::InvalidGeneralIntraReconstructionState,
        ),
        (
            R::Reconstruct {
                source: splot_recon::ReconError::WorkspaceRectOutOfBounds {
                    plane: PlaneId::Y,
                    storage: splot_recon::PlaneSize::new(4, 4).unwrap().into(),
                    rect: splot_recon::PlaneRect::new(4, 0, 1, 1).unwrap().into(),
                },
            },
            H::InvalidGeneralIntraReconstructionState,
        ),
    ] {
        assert_header_state(&general_intra_residual_error(f, off), &exp);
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
                context: "general-intra residual plan"
            }
        }
    ));

    let alloc = || Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    for (err, ctx) in [
        (
            R::NonZeroStart {
                source: CoeffLoopContextError::State(TileCoeffStateError::Allocation(alloc())),
            },
            "general-intra coefficient parse state",
        ),
        (
            R::CoeffContextState {
                source: TileCoeffStateError::Allocation(alloc()),
            },
            "general-intra coefficient context state",
        ),
    ] {
        assert!(
            matches!(general_intra_residual_error(err, off), DecodeError::Reconstruction { source: splot_recon::ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context } } if context == ctx)
        );
    }
    for src in [
        TileCoeffStateError::EmptyTileDimensions {
            mi_rows: 0,
            mi_cols: 1,
        },
        TileCoeffStateError::InvalidAdjustedTransformExtent {
            axis: "width",
            value: 0,
        },
        TileCoeffStateError::ArithmeticOverflow {
            operation: "test",
            left: usize::MAX,
            right: 1,
        },
        TileCoeffStateError::InvalidPlane { plane: 3 },
        TileCoeffStateError::InvalidDcCategory { dc_category: 3 },
        TileCoeffStateError::EmptyContextRange { axis: "columns" },
        TileCoeffStateError::CoordinateOverflow {
            coordinate: "above",
            base: 1,
            offset: usize::MAX,
        },
        TileCoeffStateError::ContextRangeOutOfBounds {
            context: "above",
            start: 2,
            end: 3,
            len: 2,
        },
        TileCoeffStateError::TransformCoordinateOutOfBounds {
            row: 4,
            col: 0,
            height: 4,
            width: 4,
        },
        TileCoeffStateError::InvalidSubsampling {
            axis: "x",
            value: 2,
        },
    ] {
        assert_header_state(
            &general_intra_residual_error(R::CoeffContextState { source: src }, off),
            &H::InvalidGeneralIntraCoefficientContextState,
        );
    }
    for ctx_str in ["general-intra reconstruction test", "intra prediction"] {
        let err = general_intra_residual_error(
            R::Reconstruct {
                source: splot_recon::ReconError::WorkspaceAllocationFailed {
                    plane: PlaneId::Y,
                    context: ctx_str,
                },
            },
            off,
        );
        assert!(
            matches!(err, DecodeError::Reconstruction { .. })
                && DecodeDiagnosticReport::from_decode_error(&err).is_none()
        );
    }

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
fn luma_and_chroma_planners_cover_all_modes_mrl_dip_cfl_and_dpcm() {
    use IntraYMode as Y;
    use SupportedChromaMode as C;
    const DIR_MODES: [Y; 8] = [
        Y::Vertical,
        Y::Horizontal,
        Y::D45,
        Y::D67,
        Y::D113,
        Y::D135,
        Y::D157,
        Y::D203,
    ];
    for b in [
        ctx_bd(0, 0, FULL, FULL, BitDepth::Eight),
        ctx(0, 0, FULL, FULL),
        ctx_bd(0, 0, 4, 4, BitDepth::Eight),
        ctx_bd(FULL, FULL, 4, 4, BitDepth::Ten),
    ] {
        for m in DIR_MODES {
            for d in [-3, 0, 2] {
                assert!(
                    rect_luma_plan(
                        &GeneralIntraBlockModes::luma_only(luma_mode(m, d)),
                        &b,
                        false,
                        FULL
                    )
                    .is_ok()
                );
            }
        }
    }
    let b8 = ctx_bd(0, 0, FULL, FULL, BitDepth::Eight);
    for (mode, d, blk, sb, exp) in [
        (Y::Vertical, 1, b8, FULL, 93),
        (Y::Horizontal, -1, b8, FULL, 177),
        (Y::D135, -1, b8, FULL, 132),
        (Y::D135, 1, b8, FULL, 138),
        (Y::D45, 0, ctx(8, 479, 1, 2), FULL, 225),
        (Y::Vertical, 0, ctx(FULL, 256, 32, FULL), FULL, 90),
        (Y::Horizontal, 0, ctx(80, 0, FULL, FULL), FULL, 180),
        (Y::D67, 3, ctx(28, 216, 2, 4), FULL, 76),
        (Y::Horizontal, 2, ctx(0, 264, 8, 4), FULL, 186),
        (Y::D203, 0, ctx(46, 0, 4, 2), FULL, 203),
        (Y::D157, -2, ctx(26, 204, 1, 2), FULL, 151),
        (Y::D67, -2, ctx(8, 336, FULL, 8), FULL, 61),
        (Y::D135, -3, ctx(FULL, 320, 8, FULL), FULL, 126),
        (Y::D67, -1, ctx(128, 0, 32, 32), 32, 64),
        (Y::D45, 0, ctx(0, 0, 4, 4), 16, 45),
        (Y::D157, 0, ctx(0, 0, 4, 4), 16, 157),
        (Y::D203, 0, ctx(0, 0, 4, 4), 16, 203),
    ] {
        assert_eq!(
            rect_luma_plan(
                &GeneralIntraBlockModes::luma_only(luma_mode(mode, d)),
                &blk,
                false,
                sb
            ),
            Ok(RectLumaPlan::Directional {
                p_angle: exp,
                mrl: None,
                use_tcq: false
            })
        );
    }
    for (ym, exp) in [
        (
            Y::SmoothVertical,
            RectLumaPlan::Smooth {
                mode: splot_recon::IntraSmoothMode::SmoothVertical,
                use_tcq: false,
            },
        ),
        (
            Y::Smooth,
            RectLumaPlan::Smooth {
                mode: splot_recon::IntraSmoothMode::Smooth,
                use_tcq: false,
            },
        ),
        (
            Y::SmoothHorizontal,
            RectLumaPlan::Smooth {
                mode: splot_recon::IntraSmoothMode::SmoothHorizontal,
                use_tcq: false,
            },
        ),
        (Y::Paeth, RectLumaPlan::Paeth { use_tcq: false }),
    ] {
        assert_eq!(
            rect_luma_plan(
                &GeneralIntraBlockModes::luma_only(luma_mode(ym, 0)),
                &ctx(0, 0, 4, 4),
                false,
                16
            ),
            Ok(exp)
        );
    }
    let dip = GeneralIntraBlockModes::luma_only(GeneralIntraLumaBlockMode {
        use_dip: 1,
        dip_transpose: 1,
        dip_mode: 2,
        ..luma_mode(Y::Dc, 0)
    });
    assert_eq!(
        rect_luma_plan(&dip, &ctx(0, 10, 2, 4), true, 16),
        Ok(RectLumaPlan::Dip {
            mode: 2,
            transpose: true,
            use_tcq: true
        })
    );

    let c0 = ctx(0, 0, 4, 4);
    for (ym, d, idx, sec, blk, exp) in [
        (
            Y::D135,
            0,
            3,
            Some(0),
            ctx(20, 216, 1, 4),
            dir_mrl(135, 3, 3, false, false),
        ),
        (
            Y::Vertical,
            0,
            3,
            Some(1),
            ctx(16, 264, 4, 4),
            dir_mrl(90, 3, 3, false, true),
        ),
        (
            Y::D45,
            -2,
            1,
            Some(0),
            ctx(32, 216, 4, 4),
            dir_mrl(40, 1, 0, true, false),
        ),
        (
            Y::D157,
            3,
            1,
            Some(0),
            ctx(26, 222, 2, 2),
            dir_mrl(167, 1, 1, false, false),
        ),
        (
            Y::D113,
            -1,
            2,
            Some(1),
            ctx(0, 316, 4, 8),
            dir_mrl(109, 2, 0, true, true),
        ),
        (
            Y::Vertical,
            0,
            1,
            Some(0),
            ctx(4, 0, 1, 4),
            dir_mrl(91, 1, 1, false, false),
        ),
        (
            Y::D67,
            -1,
            3,
            Some(0),
            ctx(0, 8, 8, 2),
            dir_mrl(64, 3, 0, true, false),
        ),
        (
            Y::D67,
            0,
            2,
            Some(0),
            ctx(22, 313, 2, 8),
            dir_mrl(246, 2, 2, false, false),
        ),
        (
            Y::Vertical,
            0,
            3,
            Some(0),
            c0,
            dir_mrl(90, 3, 0, true, false),
        ),
        (
            Y::Horizontal,
            0,
            3,
            Some(0),
            c0,
            dir_mrl(180, 3, 0, true, false),
        ),
        (Y::D45, 0, 3, Some(0), c0, dir_mrl(45, 3, 0, true, false)),
        (Y::D135, 0, 3, Some(0), c0, dir_mrl(135, 3, 0, true, false)),
        (Y::D203, 0, 3, Some(0), c0, dir_mrl(203, 3, 0, true, false)),
    ] {
        let modes = GeneralIntraBlockModes::luma_only(GeneralIntraLumaBlockMode {
            mrl: MrlSelection::from_symbols(idx, sec).unwrap(),
            ..luma_mode(ym, d)
        });
        assert_eq!(rect_luma_plan(&modes, &blk, false, 32), Ok(exp));
    }

    let plan_uv = |mode, delta, dpcm| {
        chroma_plan_for_parts(
            GeneralIntraChromaBlockMode::Prediction {
                mode,
                coeff_uv_mode: Y::Vertical.value() as u8,
                dpcm,
            },
            Y::Vertical,
            delta,
            0,
            16,
        )
    };
    for m in [
        C::Dc,
        C::Smooth,
        C::D135Follow,
        C::D113Follow,
        C::D157Follow,
        C::VerticalFollow,
        C::Vertical,
        C::HorizontalFollow,
        C::Horizontal,
        C::D45Follow,
        C::D67Follow,
        C::D45,
        C::D67,
        C::D135,
        C::D113,
        C::D203Follow,
        C::D203,
        C::D157,
        C::Paeth,
        C::SmoothVertical,
        C::SmoothHorizontal,
    ] {
        assert!(
            matches!(plan_uv(m, 0, None), RectChromaPlan::Mode(p, None) | RectChromaPlan::Directional { mode: p, angle_delta_uv: 0, dpcm: None } if p == m)
        );
    }
    let luma = luma_mode(Y::Horizontal, -2);
    let pred = GeneralIntraChromaBlockMode::Prediction {
        mode: C::HorizontalFollow,
        coeff_uv_mode: Y::Horizontal.value() as u8,
        dpcm: None,
    };
    let exp = RectChromaPlan::Directional {
        mode: C::HorizontalFollow,
        angle_delta_uv: -2,
        dpcm: None,
    };
    assert_eq!(
        chroma_plan_for_parts(pred, luma.y_mode, luma.angle_delta_y, 1, 32),
        exp
    );
    assert_eq!(
        rect_chroma_plan(
            &GeneralIntraBlockModes::from_luma_chroma_palette(luma, pred, None),
            1,
            32
        ),
        Some(exp)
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
        let exp = RectChromaPlan::Cfl {
            params,
            cfl_ds_filter_index: 1,
            sb_mib: 32,
        };
        assert_eq!(
            chroma_plan_for_parts(chroma, luma.y_mode, luma.angle_delta_y, 1, 32),
            exp
        );
        assert_eq!(
            rect_chroma_plan(
                &GeneralIntraBlockModes::from_luma_chroma_palette(luma, chroma, None),
                1,
                32
            ),
            Some(exp)
        );
    }
    for (mode, d, dpcm) in [
        (C::D135Follow, -3, None),
        (C::D113Follow, -1, None),
        (C::D157Follow, -1, None),
        (C::D135, 0, None),
        (C::VerticalFollow, -1, None),
        (C::VerticalFollow, 1, None),
        (C::Vertical, 0, None),
        (C::Vertical, 0, Some(splot_recon::DpcmDirection::Vertical)),
        (
            C::Horizontal,
            inherited_chroma_angle_delta(Y::Horizontal.value(), Y::Horizontal, 2),
            Some(splot_recon::DpcmDirection::Horizontal),
        ),
    ] {
        assert_eq!(
            plan_uv(mode, d, dpcm),
            RectChromaPlan::Directional {
                mode,
                angle_delta_uv: d,
                dpcm
            }
        );
    }
}
