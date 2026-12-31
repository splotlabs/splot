// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::symbol_decoder;
use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::span::ByteOffset;
use splot_core::symbol::CdfUpdateMode;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn cfg(allow_tcq: bool, hr_level_avg: u32) -> CoeffReadQuantConfig {
    CoeffReadQuantConfig {
        is_hidden: false,
        allow_tcq,
        hr_level_avg,
    }
}
fn enc(q: u32, c_max: u32, prefix: u32, len: u32, rem: u32) -> Vec<u8> {
    let mut e = SymbolEncoder::new();
    e.write_unary(q, c_max).unwrap();
    if q == c_max {
        e.write_unary(prefix, MAX_EXP_GOLOMB_PREFIX_BITS).unwrap();
    }
    e.write_literal(rem, len).unwrap();
    e.finish().unwrap().into_bytes()
}
fn read1(bytes: &[u8], avg: u32, level: u32, max: u32) -> Result<u32, E> {
    let mut syms = symbol_decoder(bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    CoeffReadQuantState::new(cfg(false, avg))
        .read_one(&mut syms, 0, 9, level, max)
        .map_err(GeneralIntraResidualError::into_kind)
}

#[test]
fn below_threshold_consumes_no_bits() {
    let mut syms = symbol_decoder(&[0x80], ByteOffset::new(0), CdfUpdateMode::Enabled);
    let before = syms.consumed_bits();
    let q = CoeffReadQuantState::new(cfg(false, 7))
        .read_one(&mut syms, 0, 9, 2, 5)
        .unwrap();
    ok! { q == 2 && syms.consumed_bits() == before; }
}
#[test]
fn finite_and_golomb_extensions_decode_expected_quant() {
    eqs! { read1(&enc(2, 6, 0, 4, 10), 16, 3, 3).unwrap() => 45; read1(&enc(5, 5, 1, 3, 5), 1, 2, 2).unwrap() => 21; }
}
#[test]
fn state_carries_hr_average_between_entries() {
    let mut enc = SymbolEncoder::new();
    for (un, mx, val, len) in [(3, 5, 1, 1), (1, 6, 3, 2)] {
        enc.write_unary(un, mx).unwrap();
        enc.write_literal(val, len).unwrap();
    }
    let bytes = enc.finish().unwrap().into_bytes();
    let mut syms = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let mut st = CoeffReadQuantState::new(cfg(false, 1));
    eqs! { st.read_one(&mut syms, 0, 9, 4, 4).unwrap() => 11; st.read_one(&mut syms, 1, 10, 4, 4).unwrap() => 11; }
    assert!(syms.finish().is_ok());
}
#[test]
fn invalid_max_level_is_rejected() {
    let mut syms = symbol_decoder(&[0xff, 0x80], ByteOffset::new(0), CdfUpdateMode::Enabled);
    let r = CoeffReadQuantState::new(cfg(true, 0))
        .read_one(&mut syms, 0, 9, 0, 0)
        .map_err(GeneralIntraResidualError::into_kind);
    ok! { matches!(r, Err(E::InvalidMaxLevel { max_level: 0, allow_tcq: true, .. })); }
}
#[test]
fn golomb_prefix_boundary_is_writer_backed() {
    ok! {
        read1(&enc(5, 5, 20, 22, 0), 1, 2, 2).is_ok();
        matches!(read1(&enc(5, 5, 21, 0, 0), 1, 2, 2), Err(E::OverlongGolombPrefix { index: 0 }));
    }
}
