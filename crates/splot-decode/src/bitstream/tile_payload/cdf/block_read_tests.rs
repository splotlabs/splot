// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{
    CdfSelectorAxis as Ax, FrameCdfSubset, TileCdfArray as A, TileCdfSelector as S,
};
use super::*;
use crate::bitstream::tile_payload::MvCdfSelector as Mv;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoderConfig};

const PAYLOAD: [u8; 2] = [0x00, 0x80];
#[rustfmt::skip]
const SELECTORS: &[S] = &[
    S::YModeSet, S::YModeIndex { ctx: 0 }, S::TxbSkip { plane_type: 0, tx_size: 0, ctx: 0 },
    S::UvModeCflNotAllowed { ctx: 0 }, S::IsCfl { ctx: 0 }, S::CflIndex, S::CflSign,
    S::CflAlpha { ctx: 0 }, S::CflMhccp, S::CflMhDir { size_group: 0 }, S::PaletteYMode,
    S::IntrabcMode, S::IntrabcPrecision, S::MorphPred { ctx: 0 },
    S::FscMode { ctx: 0, bsize_group: 0 }, S::DeltaQ, S::IsWarp { ctx: 0 }, S::WarpMv,
    S::WarpIdx { ctx: 0 }, S::WarpWithMvd, S::WarpPrecision { block_size: 5 },
    S::WarpDeltaParamLow { index_type: 0 }, S::WarpDeltaParamHigh { index_type: 1 },
    S::WarpDeltaParamSign, S::VTxbSkip { ctx: 3 }, S::IsLongSideDct { is_inter: 0 },
    S::IntraTxTypeLong { tx_size_sqr: 2 }, S::IntraTxTypeSet1 { tx_size_sqr: 0 },
    S::IntraTxTypeSet2 { tx_size_sqr: 1 }, S::SecTxType { is_inter: 0, tx_size_sqr: 2 },
    S::MostProbableStxSet, S::MostProbableStxSetAdst, S::CctxType, S::UseWienerNs, S::UsePcWiener,
    S::FlexRestorationType { tool: 0, plane: 0 }, S::UseAmvd { index: 4, ctx: 0 },
    S::ReadMv(Mv::AmvdJoint), S::ReadMv(Mv::AmvdIndex { comp: 0 }), S::UseBawp, S::UseBawpChroma,
    S::ExplicitBawp { ctx: 0 }, S::ExplicitBawpScale,
];

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn dec(mode: CdfUpdateMode) -> SymbolDecoder<'static> {
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
    SymbolDecoder::with_base_and_config(&PAYLOAD, ByteOffset::new(0), cfg).unwrap()
}
fn row(t: &mut TileCdfSubset, s: S) -> Vec<u16> {
    t.with_row_mut(s, |r| r.to_vec()).unwrap()
}

#[test]
fn reads_supported_block_symbol_rows() {
    let frame = FrameCdfSubset::from_defaults();
    for &sel in SELECTORS {
        let (mut dt, mut ht) = (frame.tile_copy(), frame.tile_copy());
        let (mut d, mut h) = (dec(CdfUpdateMode::Enabled), dec(CdfUpdateMode::Enabled));
        let exp = dt
            .with_row_mut(sel, |r| d.read_symbol_u16(r).unwrap())
            .unwrap();
        let got = ht.read_block_symbol_trace(sel, &mut h).unwrap();
        eqs! { got => exp; h.consumed_bits() => d.consumed_bits(); row(&mut ht, sel) => row(&mut dt, sel); }
    }
}
#[test]
fn update_mode_controls_only_selected_block_symbol_rows() {
    #[rustfmt::skip]
    const UNT: S = S::DoSplit { plane_start: 0, ctx: 0 };
    let frame = FrameCdfSubset::from_defaults();
    for &sel in SELECTORS {
        let mut en = frame.tile_copy();
        let (b_sel, b_unt) = (row(&mut en, sel), row(&mut en, UNT));
        en.read_block_symbol_trace(sel, &mut dec(CdfUpdateMode::Enabled))
            .unwrap();
        ok! { row(&mut en, sel) != b_sel; row(&mut en, UNT) == b_unt; }
        let mut dis = frame.tile_copy();
        let b_dis = row(&mut dis, sel);
        dis.read_block_symbol_trace(sel, &mut dec(CdfUpdateMode::Disabled))
            .unwrap();
        eqs! { row(&mut dis, sel) => b_dis; }
    }
}
#[test]
fn invalid_selectors_and_row_at_clamping() {
    #[rustfmt::skip]
    const CASES: [(S, S, u32, bool); 2] = [
        (S::YModeSet, S::YModeIndex { ctx: 3 }, 3, true),
        (S::YModeIndex { ctx: 2 }, S::YModeIndex { ctx: 99 }, 99, false),
    ];
    for (valid, inv, ctx, tr) in CASES {
        let mut t = FrameCdfSubset::from_defaults().tile_copy();
        let (before, mut sym) = (row(&mut t, valid), dec(CdfUpdateMode::Enabled));
        let bits = sym.consumed_bits();
        let err = if tr {
            t.read_block_symbol_trace(inv, &mut sym).unwrap_err()
        } else {
            t.read_block_symbol(inv, &mut sym).unwrap_err()
        };
        ok! {
            matches!(err, BlockSymbolTraceReadError::Cdf(TileCdfError::SelectorOutOfRange { array: A::YModeIndex, index_name: Ax::Ctx, actual, max_exclusive: 3 }) if actual == ctx);
            sym.consumed_bits() == bits; row(&mut t, valid) == before;
        }
    }
    let mut rows = [0_u8, 1, 2];
    for (i, e) in [(1, 1), (2, 2), (3, 2), (usize::MAX, 2)] {
        assert_eq!(*row_at(&mut rows, i), e);
    }
}
