// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::bitstream::tile_payload::symbol_decoder;
use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::span::ByteOffset;
use splot_core::symbol::CdfUpdateMode;

use super::*;

fn config(hr_level_avg: u32) -> CoeffReadQuantConfig {
    CoeffReadQuantConfig {
        is_hidden: false,
        allow_tcq: false,
        hr_level_avg,
    }
}

fn encode_extended(q: u32, c_max: u32, prefix: u32, length: u32, remainder: u32) -> Vec<u8> {
    let mut encoder = SymbolEncoder::new();
    encoder.write_unary(q, c_max).unwrap();
    if q == c_max {
        encoder
            .write_unary(prefix, MAX_EXP_GOLOMB_PREFIX_BITS)
            .unwrap();
    }
    encoder.write_literal(remainder, length).unwrap();
    encoder.finish().unwrap().into_bytes()
}

#[test]
fn below_threshold_consumes_no_bits() {
    let mut symbols = symbol_decoder(&[0x80], ByteOffset::new(0), CdfUpdateMode::Enabled);
    let consumed_before = symbols.consumed_bits();
    let mut state = CoeffReadQuantState::new(config(7));

    let quant = state.read_one(&mut symbols, 0, 9, 2, 5).unwrap();

    assert_eq!(quant, 2);
    assert_eq!(symbols.consumed_bits(), consumed_before);
}

#[test]
fn finite_and_golomb_extensions_decode_expected_quant() {
    let finite = encode_extended(2, 6, 0, 4, 10);
    let mut symbols = symbol_decoder(&finite, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let mut state = CoeffReadQuantState::new(config(16));
    assert_eq!(state.read_one(&mut symbols, 0, 9, 3, 3).unwrap(), 45);

    let golomb = encode_extended(5, 5, 1, 3, 5);
    let mut symbols = symbol_decoder(&golomb, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let mut state = CoeffReadQuantState::new(config(1));
    assert_eq!(state.read_one(&mut symbols, 0, 9, 2, 2).unwrap(), 21);
}

#[test]
fn state_carries_hr_average_between_entries() {
    let mut encoder = SymbolEncoder::new();
    encoder.write_unary(3, 5).unwrap();
    encoder.write_literal(1, 1).unwrap();
    encoder.write_unary(1, 6).unwrap();
    encoder.write_literal(3, 2).unwrap();
    let bytes = encoder.finish().unwrap().into_bytes();
    let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let mut state = CoeffReadQuantState::new(config(1));
    let first = state.read_one(&mut symbols, 0, 9, 4, 4).unwrap();
    let second = state.read_one(&mut symbols, 1, 10, 4, 4).unwrap();

    assert_eq!(first, 11);
    assert_eq!(second, 11);
    assert!(symbols.finish().is_ok());
}

#[test]
fn invalid_max_level_is_rejected() {
    let mut symbols = symbol_decoder(&[0xff, 0x80], ByteOffset::new(0), CdfUpdateMode::Enabled);
    let mut state = CoeffReadQuantState::new(CoeffReadQuantConfig {
        is_hidden: false,
        allow_tcq: true,
        hr_level_avg: 0,
    });
    assert!(matches!(
        state.read_one(&mut symbols, 0, 9, 0, 0),
        Err(CoeffReadQuantError::InvalidMaxLevel {
            max_level: 0,
            allow_tcq: true,
            ..
        })
    ));
}

#[test]
fn golomb_prefix_boundary_is_writer_backed() {
    let maximum = encode_extended(5, 5, 20, 22, 0);
    let mut symbols = symbol_decoder(&maximum, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let mut state = CoeffReadQuantState::new(config(1));
    assert!(state.read_one(&mut symbols, 0, 9, 2, 2).is_ok());

    let overlong = encode_extended(5, 5, 21, 0, 0);
    let mut symbols = symbol_decoder(&overlong, ByteOffset::new(0), CdfUpdateMode::Enabled);
    let mut state = CoeffReadQuantState::new(config(1));
    assert!(matches!(
        state.read_one(&mut symbols, 0, 9, 2, 2),
        Err(CoeffReadQuantError::OverlongGolombPrefix { index: 0 })
    ));
}
