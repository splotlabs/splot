// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::bitstream::tile_payload::{symbol_decoder, write_symbol};
use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::Error as CoreError;
use splot_core::error::SymbolDecoderErrorKind;
use splot_core::span::ByteOffset;
use splot_core::symbol::CdfUpdateMode;

use super::super::cdf::block_read::BlockSymbolTraceReadError;
use super::super::cdf::{FrameCdfSubset, TileCdfError, TileCdfSelector as S};
use super::super::coeff_state::TileCoeffStateErrorKind as Cs;
use super::super::general_intra_residual::GeneralIntraResidualErrorKind as ResErrKind;
use super::*;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn eob_in(size: EobPtSize) -> NonZeroCoeffEobSymbolInput {
    NonZeroCoeffEobSymbolInput { size, eob_ctx: 0 }
}
fn def_tile() -> TileCdfSubset {
    FrameCdfSubset::from_defaults().tile_copy()
}
fn enc_refined() -> (Vec<u8>, TileCdfSubset) {
    let (mut t, mut e) = (def_tile(), SymbolEncoder::new());
    let sel = S::EobPt {
        size: EobPtSize::Pt128,
        eob_ctx: 0,
    };
    write_symbol(&mut t, &mut e, sel, 3);
    write_symbol(&mut t, &mut e, S::EobExtra, 1);
    e.write_literal(1, 1).unwrap();
    (e.finish().unwrap().into_bytes(), t)
}
fn enc_pt7(size: EobPtSize, extra: u32, tail: Option<(u32, u32)>) -> Vec<u8> {
    let (mut t, mut e) = (def_tile(), SymbolEncoder::new());
    write_symbol(&mut t, &mut e, S::EobPt { size, eob_ctx: 0 }, 7);
    e.write_literal(extra, 2).unwrap();
    if let Some((v, w)) = tail {
        write_symbol(&mut t, &mut e, S::EobExtra, 1);
        e.write_literal(v, w).unwrap();
    }
    e.finish().unwrap().into_bytes()
}
fn read_eob(size: EobPtSize, pay: &[u8]) -> Result<usize, GeneralIntraResidualError> {
    let mut syms = symbol_decoder(pay, ByteOffset::new(0), CdfUpdateMode::Enabled);
    read_nonzero_coeff_eob(&mut def_tile(), &mut syms, eob_in(size))
}

#[test]
fn live_eob_read_uses_selected_cdfs_and_literal_refinement() {
    let ((pay, exp_t), mut t) = (enc_refined(), def_tile());
    let mut syms = symbol_decoder(&pay, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let read = read_nonzero_coeff_eob(&mut t, &mut syms, eob_in(EobPtSize::Pt128)).unwrap();
    ok! { read == 8; syms.symbol_count() == 3; t == exp_t; syms.finish().is_ok(); }
}
#[test]
fn live_eob_read_honors_disabled_cdf_updates() {
    let ((pay, _), mut t) = (enc_refined(), def_tile());
    let before = t.clone();
    let mut syms = symbol_decoder(&pay, ByteOffset::new(0), CdfUpdateMode::Disabled);
    let read = read_nonzero_coeff_eob(&mut t, &mut syms, eob_in(EobPtSize::Pt128)).unwrap();
    ok! { read == 8; syms.symbol_count() == 3; t == before; }
}
#[test]
fn live_eob_read_reports_truncation_and_wrapped_offsets() {
    let mut t = def_tile();
    let mut trunc = symbol_decoder(&[], ByteOffset::new(23), CdfUpdateMode::Enabled);
    let _ = read_nonzero_coeff_eob(&mut t, &mut trunc, eob_in(EobPtSize::Pt16)).unwrap();
    let mut bad = symbol_decoder(&[0x80], ByteOffset::new(31), CdfUpdateMode::Enabled);
    let err = read_eob_literal(&mut bad, 33, "eob_extra_bit").unwrap_err();
    ok! {
        matches!(trunc.finish(), Err(CoreError::InvalidSymbolDecoderState { offset, kind: SymbolDecoderErrorKind::SymbolMaxBitsTooSmall { .. }, .. }) if offset == ByteOffset::new(23));
        matches!(err.kind(), ResErrKind::EobLiteralRead { syntax: "eob_extra_bit", source: CoreError::InvalidSymbolDecoderState { offset, kind: SymbolDecoderErrorKind::LiteralWidthTooLarge { requested: 33, max: 32 }, .. } } if *offset == ByteOffset::new(32));
    }
}
#[test]
fn error_classifier_and_pt512_pt1024_eob_extra() {
    use CoeffParseErrorClass as C;
    use ResErrKind as E;
    let eof = CoreError::UnexpectedEof {
        offset: ByteOffset::new(23),
        needed: 1,
    };
    let alloc = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    let c = |k: E, s| classify_coeff_parse_error(&k.into(), s);
    let rq = E::CoeffRemainderLiteralRead {
        index: 0,
        syntax: "coeff_rem",
        source: eof,
    };
    eqs! {
        c(E::InvalidPt512EobExtra { eob_pt_extra: 3 }, "5.20.7.27") => C::Malformed { spec_section: "6.19.7.23" };
        c(E::OverlongGolombPrefix { index: 0 }, "5.20.7.27") => C::Malformed { spec_section: "6.19.7.24" };
        c(E::QuantMagnitudeOutOfRange { index: 0, magnitude: 1 << 20 }, "5.20.7.27") => C::Malformed { spec_section: "6.19.7.23" };
        c(E::CoeffSymbolRead(BlockSymbolTraceReadError::Cdf(TileCdfError::UnexpectedSelector)), "5.20.7.27") => C::EntropyState;
        c(E::InvalidEobPoint { eob_pt: 12 }, "5.20.7.27") => C::CoefficientState;
        c(E::CoeffParseState(Cs::Allocation(alloc).into()), "5.20.7.27") => C::Allocation;
        c(E::EobLiteralRead { syntax: "eob_extra_bit", source: eof }, "5.20.6.3") => C::Malformed { spec_section: "5.20.6.3" };
        c(rq, "5.20.7.27") => C::Malformed { spec_section: "5.20.7.28" };
        read_eob(EobPtSize::Pt512, &enc_pt7(EobPtSize::Pt512, 2, Some((127, 7)))).unwrap() => 512;
        read_eob(EobPtSize::Pt1024, &enc_pt7(EobPtSize::Pt1024, 3, Some((0, 8)))).unwrap() => 769;
    }
    ok! { matches!(read_eob(EobPtSize::Pt512, &enc_pt7(EobPtSize::Pt512, 3, None)).map_err(GeneralIntraResidualError::into_kind), Err(E::InvalidPt512EobExtra { eob_pt_extra: 3 })); }
}
