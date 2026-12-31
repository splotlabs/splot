// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{
    CflMultiDirection, CflParams, FrameCdfSubset, GeneralIntraChromaBlockMode,
    GeneralIntraLumaBlockMode, IntraJointMode, MrlSelection, SupportedChromaMode, TileCdfSelector,
};
use crate::codec_shared::tile_payload::general_intra_residual::{
    FrameQmScope, FrameQmSegmentScope,
};
use crate::{DecodeDiagnosticDetails, DecodeDiagnosticReport, DecodeSourceIssueKind};
use splot_core::symbol::SymbolDecoder;
use splot_recon::BitDepth;

const FULL: usize = 16;

macro_rules! t_items {
    ($($i:item)*) => { $($i)* };
}

t_items! {
fn assert_malformed(err: &DecodeError, section: &str, offset: ByteOffset, needle: &str) {
    assert!(matches!(
        err,
        DecodeError::MalformedSource { issue }
            if issue.kind() == DecodeSourceIssueKind::TilePayloadParseError
                && issue.rule_id().is_none() && issue.spec_section() == Some(section)
                && issue.offset() == Some(offset) && issue.message().contains(needle)
    ));
    let report = DecodeDiagnosticReport::from_decode_error(err).unwrap();
    assert!(report.diagnostic.spec_section == Some(section) && matches!(report.details, DecodeDiagnosticDetails::MalformedSource(_)));
}

fn assert_header_state(err: &DecodeError, expected: &crate::DecodeHeaderStateError) {
    assert!(matches!(err, DecodeError::HeaderState { source } if **source == *expected));
    assert!(DecodeDiagnosticReport::from_decode_error(err).is_none());
}

fn cdf_trace_err(sel: TileCdfSelector, zero_first: bool) -> crate::bitstream::tile_payload::BlockSymbolTraceReadError {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    if zero_first { tile.with_row_mut(sel, |row| row[0] = 0).unwrap(); }
    let before = tile.clone();
    let mut syms = SymbolDecoder::new(&[0x80]).unwrap();
    let err = tile.read_block_symbol_trace(sel, &mut syms).unwrap_err();
    assert_eq!(tile, before);
    err
}

#[test]
fn general_intra_mode_residual_and_palette_error_taxonomy() {
    use crate::DecodeHeaderStateError as H;
    use crate::bitstream::tile_payload::BlockSymbolTraceReadError as Bst;
    use crate::bitstream::tile_payload::GeneralIntraBlockModeErrorKind as M;
    use crate::bitstream::tile_payload::GeneralIntraResidualErrorKind as R;
    use TileCdfSelector as S;
    use crate::bitstream::tile_payload::TileCoeffStateErrorKind as Tcs;
    use splot_recon::ReconError as Re;
    fn assert_send<T: Send>() {}

    let (off, src_off, eof_msg) = (ByteOffset::new(42), ByteOffset::new(47), "unexpected end of input at byte 47");
    let eof = |offset| splot_core::Error::UnexpectedEof { offset, needed: 1 };
    let bad_sym = || splot_core::Error::InvalidSymbolDecoderState {
        offset: ByteOffset::new(48), bit_offset: splot_core::span::BitOffset::from_bits(3),
        kind: splot_core::error::SymbolDecoderErrorKind::InvalidArithmeticRange,
    };

    assert_malformed(&general_intra_block_mode_error(M::InvalidUvMode { uv_mode: 13 }.into(), off), GENERAL_INTRA_MODE_SPEC_SECTION, off, "out-of-range uv_mode 13");
    assert_header_state(&general_intra_block_mode_error(M::InvalidCflMhDirection { direction: 3 }.into(), off), &H::InvalidGeneralIntraMhccpDirection);
    for f in [
        M::SymbolRead { reason: "intra_y_mode_set", source: Bst::Symbol(eof(src_off)) },
        M::SymbolRead { reason: "intra_y_mode_offset", source: Bst::Symbol(eof(src_off)) },
        M::Literal { reason: "intra_y_second_mode", source: eof(src_off) },
    ] {
        assert_malformed(&general_intra_block_mode_error(f.into(), off), GENERAL_INTRA_MODE_SPEC_SECTION, off, eof_msg);
    }
    for source in [cdf_trace_err(S::YModeIndex { ctx: usize::MAX }, false), cdf_trace_err(S::YModeSet, true), Bst::Symbol(bad_sym())] {
        assert_header_state(&general_intra_block_mode_error(M::SymbolRead { reason: "intra_y_mode_set", source }.into(), off), &H::InvalidGeneralIntraModeState);
    }

    let golomb = R::OverlongGolombPrefix { index: 0 };
    let mag_oob = R::QuantMagnitudeOutOfRange { index: 0, magnitude: 1 << 20 };
    let eob_err = R::InvalidPt512EobExtra { eob_pt_extra: 3 };
    for (f, sec, needle) in [
        (R::PaletteSymbolRead { source: Bst::Symbol(eof(src_off)) }, "5.20.8.4", eof_msg),
        (R::PaletteLiteral { reason: "palette_direction", source: eof(src_off) }, "5.20.8.4", eof_msg),
        (R::PaletteInvalidIdentityRow, "6.19.8.3", "invalid on the first row"),
        (R::InvalidTransformPartitionDimensions { width: 4, height: 1 }, "6.19.6.3", "invalid dimensions 4x1"),
        (eob_err, "6.19.7.23", ""),
        (golomb, "6.19.7.24", ""),
        (mag_oob, "6.19.7.23", ""),
        (R::TransformPartitionRead { source: Bst::Symbol(eof(off)) }, "5.20.6.3", ""),
        (R::TransformTypeRead { source: Bst::Symbol(eof(off)) }, "5.20.8.2", ""),
    ] {
        assert_malformed(&general_intra_residual_error(f.into(), off), sec, off, needle);
    }

    let tr = |ctx, z| cdf_trace_err(S::IdentityRowY { ctx }, z);
    let rect_oob = Re::WorkspaceRectOutOfBounds {
        plane: PlaneId::Y,
        storage: splot_recon::PlaneSize::new(4, 4).unwrap().into(),
        rect: splot_recon::PlaneRect::new(4, 0, 1, 1).unwrap().into(),
    };
    let (h_rec, h_pal) = (H::InvalidGeneralIntraReconstructionState, H::InvalidGeneralIntraPaletteEntropyState);
    for (f, exp) in [
        (R::PaletteSymbolRead { source: tr(usize::MAX, false) }, &h_pal),
        (R::PaletteSymbolRead { source: tr(0, true) }, &h_pal),
        (R::PaletteLiteral { reason: "palette_direction", source: bad_sym() }, &h_pal),
        (R::PaletteColorIndex { color_index: 3, palette_size: 2 }, &H::InvalidGeneralIntraPaletteColorState),
        (R::QuantLength { expected: 64, actual: 63 }, &h_rec),
        (R::PredictionLength { expected: 64, actual: 63 }, &h_rec),
        (R::InvalidReconstructionState { context: "test" }, &h_rec),
        (R::InvalidDirectionalEdgeState, &H::InvalidGeneralIntraDirectionalEdgeState),
        (R::TransformTypeRead { source: tr(usize::MAX, false) }, &H::InvalidGeneralIntraCoefficientEntropyState),
        (R::TransformPartitionGeometry { table: "test", index: usize::MAX }, &H::InvalidGeneralIntraCoefficientState),
        (R::Reconstruct { source: Re::InvalidParameter { context: "InvalidPlaneTxType" } }, &h_rec),
        (R::Reconstruct { source: rect_oob }, &h_rec),
    ] {
        assert_header_state(&general_intra_residual_error(f.into(), off), exp);
    }

    assert_header_state(&general_intra_residual_plan_error(ResidualPlanError::InvalidGeometry), &H::InvalidBlockGeometry);

    let alloc = || Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    for (err, ctx) in [
        (R::CoeffParseState(Tcs::Allocation(alloc()).into()), "general-intra coefficient parse state"),
        (R::CoeffContextState { source: Tcs::Allocation(alloc()).into() }, "general-intra coefficient context state"),
    ] {
        assert!(matches!(general_intra_residual_error(err.into(), off), DecodeError::Reconstruction { source } if matches!(&*source, Re::WorkspaceAllocationFailed { plane: PlaneId::Y, context } if *context == ctx)));
    }
    for source in [
        Tcs::EmptyTileDimensions { mi_rows: 0, mi_cols: 1 },
        Tcs::ArithmeticOverflow { operation: "test", left: usize::MAX, right: 1 },
        Tcs::InvalidPlane { plane: 3 },
        Tcs::InvalidDcCategory { dc_category: 3 },
        Tcs::EmptyContextRange { axis: "columns" },
        Tcs::CoordinateOverflow { coordinate: "above", base: 1, offset: usize::MAX },
        Tcs::ContextRangeOutOfBounds { context: "above", start: 2, end: 3, len: 2 },
        Tcs::InvalidSubsampling { axis: "x", value: 2 },
    ] {
        assert_header_state(&general_intra_residual_error(R::CoeffContextState { source: source.into() }.into(), off), &H::InvalidGeneralIntraCoefficientContextState);
    }
    for context in ["general-intra reconstruction test", "intra prediction"] {
        let err = general_intra_residual_error(R::Reconstruct { source: Re::WorkspaceAllocationFailed { plane: PlaneId::Y, context } }.into(), off);
        assert!(matches!(err, DecodeError::Reconstruction { .. }) && DecodeDiagnosticReport::from_decode_error(&err).is_none());
    }

    assert_send::<GeneralIntraReconCommand>();
    let bs = BlockSize::new(6).unwrap();
    assert_eq!(luma_tx_partition_context(Some(TxMode::Select), bs, false), Some(LumaTransformPartitionContext::new(bs)));
    assert_eq!(luma_tx_partition_context(Some(TxMode::Select), bs, true), None);
    assert_eq!(luma_tx_partition_context(Some(TxMode::Largest), bs, false), None);

    let mut le8 = [[15u8; 3]; 16];
    le8[1][0] = 8;
    let (_qm, _seg) = (FrameQmScope::install(Some(splot_recon::QmFrameLevels { levels_gt8: [15; 3], levels_le8: le8 })), FrameQmSegmentScope::install(0));
    let (mut fresh, mut ws, mut bd) = (GeneralIntraReconScratch::<u16>::default(), crate::pipeline::reconstruct::new_general_intra_workspace(32, 32, BitDepth::Ten, splot_recon::PixelFormat::Yuv420).unwrap(), tp::TileBlockDecodedState::default());
    fresh.residual.quantizer.install_snapshot(&tp::FrameQuantizerSnapshot::capture());
    let ie = crate::prediction::intra_edge::IntraEdgeCtx { enable_ibp: false, enable_intra_edge_filter: false, above_smooth: false, left_smooth: false, chroma_above_smooth: false, chroma_left_smooth: false };
    let cmd = GeneralIntraReconCommand { intra_edge: ie, plane_count: 0, segment_id: 1, plane_start: 0, qindex: 180, luma_transform_type_context: LumaTransformTypeContext::new(IntraYMode::Dc, 0) };
    cmd.reconstruct(crate::test_support::test_backend(), &ResidualPlaneArena::default(), &[], &mut fresh, &mut ws, &mut bd, ByteOffset::new(0)).unwrap();
    assert_eq!(fresh.residual.quantizer.block_qm_level(PlaneId::Y, 0, 8, 8), Some((8, 0)));
}

fn ctx_bd(r: usize, c: usize, w: usize, h: usize, bd: BitDepth) -> BlockCtx {
    BlockCtx::new(BlockRect::new(r, c, TxShape::from_luma_4x4(w, h).unwrap()), 480, 270, bd, splot_core::headers::sequence::ChromaFormatIdc::Yuv420)
}
fn ctx(r: usize, c: usize, w: usize, h: usize) -> BlockCtx { ctx_bd(r, c, w, h, BitDepth::Ten) }
fn luma_mode(y_mode: IntraYMode, angle_delta_y: i8) -> GeneralIntraLumaBlockMode {
    GeneralIntraLumaBlockMode {
        y_mode, angle_delta_y, intra_joint_mode: IntraJointMode::DC, mrl: MrlSelection::Disabled,
        fsc_mode: 0, use_dip: 0, dip_transpose: 0, dip_mode: 0, use_dpcm_y: 0, dpcm_mode_y: 0,
    }
}
fn dir_mrl(p_angle: u16, mrl_index: u8, above_mrl_index: u8, is_sb_boundary: bool, secondary_mrl: bool) -> RectLumaPlan {
    RectLumaPlan::Directional { p_angle, mrl: Some(LumaMrlPlan { mrl_index, above_mrl_index, is_sb_boundary, secondary_mrl }), use_tcq: false }
}

#[test]
fn luma_and_chroma_planners_cover_all_modes_mrl_dip_cfl_and_dpcm() {
    use IntraYMode as Y;
    use SupportedChromaMode as C;
    use splot_recon::IntraSmoothMode as Sm;
    const DIR_MODES: [Y; 8] = [Y::Vertical, Y::Horizontal, Y::D45, Y::D67, Y::D113, Y::D135, Y::D157, Y::D203];
    let plan_y = |m, blk: &BlockCtx, tcq, sb| rect_luma_plan(&GeneralIntraBlockModes::luma_only(m), blk, tcq, sb);

    for b in [ctx_bd(0, 0, FULL, FULL, BitDepth::Eight), ctx(0, 0, FULL, FULL), ctx_bd(0, 0, 4, 4, BitDepth::Eight), ctx_bd(FULL, FULL, 4, 4, BitDepth::Ten)] {
        for m in DIR_MODES {
            for d in [-3, 0, 2] { assert!(plan_y(luma_mode(m, d), &b, false, FULL).is_ok()); }
        }
    }
    let b8 = ctx_bd(0, 0, FULL, FULL, BitDepth::Eight);
    for (mode, d, blk, sb, p_angle) in [
        (Y::Vertical, 1, b8, FULL, 93), (Y::Horizontal, -1, b8, FULL, 177),
        (Y::D135, -1, b8, FULL, 132), (Y::D135, 1, b8, FULL, 138),
        (Y::D45, 0, ctx(8, 479, 1, 2), FULL, 225), (Y::Vertical, 0, ctx(FULL, 256, 32, FULL), FULL, 90),
        (Y::Horizontal, 0, ctx(80, 0, FULL, FULL), FULL, 180), (Y::D67, 3, ctx(28, 216, 2, 4), FULL, 76),
        (Y::Horizontal, 2, ctx(0, 264, 8, 4), FULL, 186), (Y::D203, 0, ctx(46, 0, 4, 2), FULL, 203),
        (Y::D157, -2, ctx(26, 204, 1, 2), FULL, 151), (Y::D67, -2, ctx(8, 336, FULL, 8), FULL, 61),
        (Y::D135, -3, ctx(FULL, 320, 8, FULL), FULL, 126), (Y::D67, -1, ctx(128, 0, 32, 32), 32, 64),
        (Y::D45, 0, ctx(0, 0, 4, 4), 16, 45), (Y::D157, 0, ctx(0, 0, 4, 4), 16, 157), (Y::D203, 0, ctx(0, 0, 4, 4), 16, 203),
    ] {
        assert_eq!(plan_y(luma_mode(mode, d), &blk, false, sb), Ok(RectLumaPlan::Directional { p_angle, mrl: None, use_tcq: false }));
    }
    let c0 = ctx(0, 0, 4, 4);
    for (ym, exp) in [
        (Y::SmoothVertical, RectLumaPlan::Smooth { mode: Sm::SmoothVertical, use_tcq: false }),
        (Y::Smooth, RectLumaPlan::Smooth { mode: Sm::Smooth, use_tcq: false }),
        (Y::SmoothHorizontal, RectLumaPlan::Smooth { mode: Sm::SmoothHorizontal, use_tcq: false }),
        (Y::Paeth, RectLumaPlan::Paeth { use_tcq: false }),
    ] {
        assert_eq!(plan_y(luma_mode(ym, 0), &c0, false, 16), Ok(exp));
    }
    let dip = GeneralIntraLumaBlockMode { use_dip: 1, dip_transpose: 1, dip_mode: 2, ..luma_mode(Y::Dc, 0) };
    assert_eq!(plan_y(dip, &ctx(0, 10, 2, 4), true, 16), Ok(RectLumaPlan::Dip { mode: 2, transpose: true, use_tcq: true }));

    for (ym, d, idx, sec, blk, angle, above, sb_b) in [
        (Y::D135, 0, 3, 0, ctx(20, 216, 1, 4), 135, 3, false), (Y::Vertical, 0, 3, 1, ctx(16, 264, 4, 4), 90, 3, false),
        (Y::D45, -2, 1, 0, ctx(32, 216, 4, 4), 40, 0, true), (Y::D157, 3, 1, 0, ctx(26, 222, 2, 2), 167, 1, false),
        (Y::D113, -1, 2, 1, ctx(0, 316, 4, 8), 109, 0, true), (Y::Vertical, 0, 1, 0, ctx(4, 0, 1, 4), 91, 1, false),
        (Y::D67, -1, 3, 0, ctx(0, 8, 8, 2), 64, 0, true), (Y::D67, 0, 2, 0, ctx(22, 313, 2, 8), 246, 2, false),
        (Y::Vertical, 0, 3, 0, c0, 90, 0, true), (Y::Horizontal, 0, 3, 0, c0, 180, 0, true),
        (Y::D45, 0, 3, 0, c0, 45, 0, true), (Y::D135, 0, 3, 0, c0, 135, 0, true), (Y::D203, 0, 3, 0, c0, 203, 0, true),
    ] {
        let mode = GeneralIntraLumaBlockMode { mrl: MrlSelection::from_symbols(idx, Some(sec)).unwrap(), ..luma_mode(ym, d) };
        assert_eq!(plan_y(mode, &blk, false, 32), Ok(dir_mrl(angle, idx, above, sb_b, sec == 1)));
    }

    let plan_uv = |mode, delta, dpcm| {
        let c = GeneralIntraChromaBlockMode::Prediction { mode, coeff_uv_mode: Y::Vertical.value() as u8, dpcm };
        chroma_plan_for_parts(c, Y::Vertical, delta, 0, 16)
    };
    for m in [
        C::Dc, C::Smooth, C::D135Follow, C::D113Follow, C::D157Follow, C::VerticalFollow, C::Vertical,
        C::HorizontalFollow, C::Horizontal, C::D45Follow, C::D67Follow, C::D45, C::D67, C::D135, C::D113,
        C::D203Follow, C::D203, C::D157, C::Paeth, C::SmoothVertical, C::SmoothHorizontal,
    ] {
        assert!(matches!(plan_uv(m, 0, None), RectChromaPlan::Mode(p, None) | RectChromaPlan::Directional { mode: p, angle_delta_uv: 0, dpcm: None } if p == m));
    }
    let luma = luma_mode(Y::Horizontal, -2);
    let pred = GeneralIntraChromaBlockMode::Prediction { mode: C::HorizontalFollow, coeff_uv_mode: Y::Horizontal.value() as u8, dpcm: None };
    let exp = RectChromaPlan::Directional { mode: C::HorizontalFollow, angle_delta_uv: -2, dpcm: None };
    let with_uv = |c| GeneralIntraBlockModes::from_luma_chroma_palette(luma, c, None);
    assert_eq!(chroma_plan_for_parts(pred, luma.y_mode, luma.angle_delta_y, 1, 32), exp);
    assert_eq!(rect_chroma_plan(&with_uv(pred), 1, 32), Some(exp));
    assert_eq!(rect_chroma_plan(&GeneralIntraBlockModes::luma_only(luma), 1, 32), None);
    for params in [
        CflParams::Explicit { alpha_u: 3, alpha_v: -4 },
        CflParams::DerivedAlpha,
        CflParams::Multi { direction: CflMultiDirection::Direct },
        CflParams::Multi { direction: CflMultiDirection::Above },
        CflParams::Multi { direction: CflMultiDirection::Left },
    ] {
        let chroma = GeneralIntraChromaBlockMode::Cfl(params);
        let exp = RectChromaPlan::Cfl { params, cfl_ds_filter_index: 1, sb_mib: 32 };
        assert_eq!(chroma_plan_for_parts(chroma, luma.y_mode, luma.angle_delta_y, 1, 32), exp);
        assert_eq!(rect_chroma_plan(&with_uv(chroma), 1, 32), Some(exp));
    }
    let inherited = inherited_chroma_angle_delta(Y::Horizontal.value(), Y::Horizontal, 2);
    for (mode, angle_delta_uv, dpcm) in [
        (C::D135Follow, -3, None), (C::D113Follow, -1, None), (C::D157Follow, -1, None),
        (C::D135, 0, None), (C::VerticalFollow, -1, None), (C::VerticalFollow, 1, None),
        (C::Vertical, 0, None), (C::Vertical, 0, Some(splot_recon::DpcmDirection::Vertical)),
        (C::Horizontal, inherited, Some(splot_recon::DpcmDirection::Horizontal)),
    ] {
        assert_eq!(plan_uv(mode, angle_delta_uv, dpcm), RectChromaPlan::Directional { mode, angle_delta_uv, dpcm });
    }
}
}
