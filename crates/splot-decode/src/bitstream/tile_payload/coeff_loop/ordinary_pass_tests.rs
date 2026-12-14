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
use super::super::super::coeff_state::{CoeffBlockLines, TileCoeffContextState};
use super::super::transform_block::{CoeffTransformBlockInput, decode_ordinary_transform_block};
use super::super::{
    EobPtSize, NonZeroCoeffBlockStart, TX_GEOMETRY, read_nonzero_coeff_block_start,
};

#[rustfmt::skip]
const EOB16: S = S::EobPt { size: EobPtSize::Pt16, eob_ctx: 0 };
#[rustfmt::skip]
const DC0: S = S::DcSign { plane_type: 0, group: 0, ctx: 0 };

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

type LiveOut<'a> = (
    usize,
    [i32; 16],
    TileCoeffContextState,
    TileCdfSubset,
    SymbolDecoder<'a>,
);

fn new_tile() -> TileCdfSubset {
    FrameCdfSubset::from_defaults().tile_copy()
}
fn new_state() -> TileCoeffContextState {
    TileCoeffContextState::new_for_tile_chroma(0..4, 0..4, ChromaFormatIdc::Yuv444).unwrap()
}
fn read_start(t: &mut TileCdfSubset, syms: &mut SymbolDecoder<'_>) -> NonZeroCoeffBlockStart {
    read_nonzero_coeff_block_start(t, syms, &TX_GEOMETRY[0], 0, false).unwrap()
}
fn inp(
    lines: &CoeffBlockLines,
    start: NonZeroCoeffBlockStart,
    (lossless, parity_hiding, use_tcq): (bool, bool, bool),
) -> CoeffTransformBlockInput<'_> {
    let tx_class = splot_recon::tx_class(0);
    CoeffTransformBlockInput {
        plane: 0,
        start,
        lines,
        tx_class,
        parity_hiding,
        use_tcq,
        lossless,
        scan_order: false,
    }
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
fn run_live(pay: &[u8], flags: (bool, bool, bool)) -> LiveOut<'_> {
    let (mut t, mut st) = (new_tile(), new_state());
    let mut syms = symbol_decoder(pay, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let start = read_start(&mut t, &mut syms);
    let (mut quant, lines) = ([0; 16], st.block_lines(0, [1, 1, 1, 1]).unwrap());
    let i = inp(&lines, start, flags);
    let end = decode_ordinary_transform_block(&mut st, &mut t, &mut syms, i, &mut quant).unwrap();
    #[cfg(feature = "block-evidence")]
    let end = end.quant_end;
    (end, quant, st, t, syms)
}
fn check_st(st: &mut TileCoeffContextState, dc: u8) {
    ok! { st.dc_lines_and_levels(0).unwrap().2.iter().all(|&w| w == 0); }
    eqs! {
        (st.above_level(0).unwrap()[1], st.left_level(0).unwrap()[1]) => (4, 4);
        (st.above_dc(0).unwrap()[1], st.left_dc(0).unwrap()[1]) => (dc, dc);
    }
}

#[test]
fn staged_ordinary_live_path_reads_base_br_sign_quant_and_commits() {
    #[rustfmt::skip]
    const SEQ: [(S, u8); 4] = [
        (EOB16, 0), (S::Coeff(C::BaseLfEob { tx_size: 0, ctx: 0 }), 4),
        (S::Coeff(C::BrLf { ctx: 0 }), 3), (DC0, 1),
    ];
    let (pay, exp_t) = enc(&SEQ, |_, e| {
        e.write_unary(1, 5).unwrap();
        e.write_literal(1, 1).unwrap();
    });
    let (end, quant, mut st, tile, syms) = run_live(&pay, (true, true, true));
    eqs! { (end, quant[0], syms.symbol_count()) => (1, -11, 7); tile => exp_t; }
    check_st(&mut st, 1);
    assert!(syms.finish().is_ok());
}

#[test]
fn staged_ordinary_live_path_applies_evolving_tcq_state() {
    const fn lf(ctx: usize, tcq_ctx: usize) -> S {
        S::Coeff(C::BaseLf {
            tx_size: 0,
            ctx,
            tcq_ctx,
        })
    }
    #[rustfmt::skip]
    const SEQ: [(S, u8); 5] = [
        (EOB16, 2), (S::EobExtra, 0), (S::Coeff(C::BaseLfEob { tx_size: 0, ctx: 1 }), 0),
        (lf(9, 0), 2), (lf(2, 1), 1),
    ];
    let (pay, mut exp_t) = enc(&SEQ, |t, e| {
        e.write_literal(0, 1).unwrap();
        e.write_literal(0, 1).unwrap();
        write_symbol(t, e, DC0, 0);
    });
    let mut def_t = new_tile();
    let (end, quant, mut st, mut tile, syms) = run_live(&pay, (false, false, true));
    let row = |t: &mut TileCdfSubset, s| t.with_row_mut(s, |r| r.to_vec());
    eqs! {
        (end, &quant[..5], syms.symbol_count()) => (5, &[1, 2, 0, 0, 4][..], 8);
        row(&mut tile, lf(2, 1)) => row(&mut exp_t, lf(2, 1));
        row(&mut tile, lf(2, 0)) => row(&mut def_t, lf(2, 0));
    }
    check_st(&mut st, 2);
    ok! { row(&mut tile, lf(2, 1)) != row(&mut def_t, lf(2, 1)); tile == exp_t; syms.finish().is_ok(); }
}

#[test]
fn staged_ordinary_preflight_and_block_lines_bounds() {
    #[rustfmt::skip]
    const BADS: [(usize, [usize; 4]); 4] = [
        (0, [usize::MAX >> 2, 1, 1, 1]), (0, [4, 1, 1, 1]), (0, [3, 1, 0, 1]), (3, [1, 1, 1, 1]),
    ];
    let (pay, _) = enc(&[(EOB16, 0)], |_, _| {});
    for (pl, qlen) in [(1, 16), (0, 17)] {
        let (mut tile, mut st) = (new_tile(), new_state());
        let mut syms = symbol_decoder(&pay, ByteOffset::new(0), CdfUpdateMode::Enabled);
        let start = read_start(&mut tile, &mut syms);
        let (tb, sb, cp) = (tile.clone(), st.clone(), syms.checkpoint());
        let lines = st.block_lines(pl, [1, 1, 1, 1]).unwrap();
        let i = inp(&lines, start, (true, false, false));
        let res =
            decode_ordinary_transform_block(&mut st, &mut tile, &mut syms, i, &mut vec![0; qlen]);
        ok! { res.is_err(); st == sb; tile == tb; syms.checkpoint() == cp; }
    }
    let st = new_state();
    for (p, r) in BADS {
        assert!(st.block_lines(p, r).is_err());
    }
    eqs! { st.block_lines(0, [3, 1, 4, 1]).unwrap().x4 => 3; }
}
