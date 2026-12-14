// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::bitstream::tile_payload::{symbol_decoder, write_symbol};
use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoder};

use super::super::super::cdf::{
    CoeffCdfSelector as C, FrameCdfSubset, TileCdfSelector as S, TileCdfSubset,
};
use super::super::super::coeff_state::TileCoeffContextState;
use super::super::read_quant::CoeffReadQuantError;
use super::super::{EobPtSize, TX_GEOMETRY, read_nonzero_coeff_block_start};
use super::*;

#[rustfmt::skip]
const EOB16: S = S::EobPt { size: EobPtSize::Pt16, eob_ctx: 0 };
#[rustfmt::skip]
const SIGN4: S = S::Coeff(C::IdtxSign { tx_size_ctx: 0, ctx: 4 });

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn new_tile() -> TileCdfSubset {
    FrameCdfSubset::from_defaults().tile_copy()
}
fn ctx() -> TileCoeffContextState {
    TileCoeffContextState::new_for_tile_chroma(0..4, 0..4, ChromaFormatIdc::Yuv444).unwrap()
}
fn decode(
    st: &mut TileCoeffContextState,
    t: &mut TileCdfSubset,
    syms: &mut SymbolDecoder<'_>,
    q: &mut [i32; 16],
) -> Result<usize, CoeffFscBranchError> {
    let start = read_nonzero_coeff_block_start(t, syms, &TX_GEOMETRY[0], 0, false).unwrap();
    decode_fsc_transform_block(
        st,
        t,
        syms,
        &start,
        &st.block_lines(0, [1, 1, 1, 1]).unwrap(),
        q,
    )
}
fn clear(st: &mut TileCoeffContextState) -> bool {
    st.dc_lines_and_levels(0).unwrap().2.iter().all(|&w| w == 0)
}
fn enc(
    syms: &[(S, u8)],
    tail: impl FnOnce(&mut TileCdfSubset, &mut SymbolEncoder),
) -> (Vec<u8>, TileCdfSubset) {
    let (mut t, mut e) = (new_tile(), SymbolEncoder::new());
    for &(sel, sym) in syms {
        write_symbol(&mut t, &mut e, sel, sym);
    }
    tail(&mut t, &mut e);
    (e.finish().unwrap().into_bytes(), t)
}
fn assert_decodes_fsc_pair(st: &mut TileCoeffContextState) {
    #[rustfmt::skip]
    const SEQ: [(S, u8); 6] = [
        (EOB16, 1), (S::Coeff(C::BaseBob { tx_size_ctx: 0, ctx: 2 }), 2),
        (S::Coeff(C::BrIdtx { tx_size_ctx: 0, ctx: 0 }), 3),
        (S::Coeff(C::BaseIdtx { tx_size_ctx: 0, ctx: 3 }), 3),
        (S::Coeff(C::BrIdtx { tx_size_ctx: 0, ctx: 5 }), 3),
        (S::Coeff(C::IdtxSign { tx_size_ctx: 0, ctx: 0 }), 1),
    ];
    let (pay, exp_t) = enc(&SEQ, |t, e| {
        e.write_unary(1, 5).unwrap();
        e.write_literal(1, 1).unwrap();
        write_symbol(t, e, SIGN4, 0);
        e.write_unary(1, 5).unwrap();
        e.write_literal(1, 1).unwrap();
    });
    let (mut t, mut quant, mut exp) = (new_tile(), [0; 16], [0; 16]);
    (exp[11], exp[15]) = (-9, 9);
    let mut syms = symbol_decoder(&pay, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let end = decode(st, &mut t, &mut syms, &mut quant).unwrap();
    eqs! {
        (end, quant, syms.symbol_count()) => (16, exp, 13);
        (st.above_level(0).unwrap()[1], st.left_level(0).unwrap()[1], st.above_dc(0).unwrap()[1]) => (4, 4, 0);
    }
    ok! { t == exp_t; syms.finish().is_ok(); clear(st); }
}

#[test]
fn fsc_block_reads_bob_idtx_br_sign_quant_and_commits() {
    assert_decodes_fsc_pair(&mut ctx());
}
#[test]
fn fsc_block_overlong_remainder_fails_and_leaves_the_grid_and_context_clean() {
    #[rustfmt::skip]
    const SEQ: [(S, u8); 4] = [
        (EOB16, 0), (S::Coeff(C::BaseBob { tx_size_ctx: 0, ctx: 2 }), 2),
        (S::Coeff(C::BrIdtx { tx_size_ctx: 0, ctx: 0 }), 3),
        (S::Coeff(C::IdtxSign { tx_size_ctx: 0, ctx: 0 }), 0),
    ];
    let (pay, _) = enc(&SEQ, |_, e| {
        e.write_unary(5, 5).unwrap();
        e.write_unary(21, 21).unwrap();
    });
    let (mut t, mut st, mut quant) = (new_tile(), ctx(), [0; 16]);
    let before = st.clone();
    let mut syms = symbol_decoder(&pay, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let res = decode(&mut st, &mut t, &mut syms, &mut quant);
    ok! { matches!(res, Err(CoeffFscBranchError::ReadQuant(CoeffReadQuantError::OverlongGolombPrefix { index: 0 }))); }
    for p in 0..3 {
        eqs! { st.above_line(p).unwrap() => before.above_line(p).unwrap(); st.left_line(p).unwrap() => before.left_line(p).unwrap(); }
    }
    assert!(clear(&mut st));
    assert_decodes_fsc_pair(&mut st);
}
#[test]
fn fsc_block_at_payload_end_decodes_without_panicking_and_cleans_the_grid() {
    let (pay, _) = enc(&[(EOB16, 1)], |_, _| {});
    let (mut t, mut st, mut quant) = (new_tile(), ctx(), [0; 16]);
    let mut syms = symbol_decoder(&pay, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let _ = decode(&mut st, &mut t, &mut syms, &mut quant);
    assert!(clear(&mut st));
}
