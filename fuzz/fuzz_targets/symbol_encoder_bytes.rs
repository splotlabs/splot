// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_core::symbol::{
    CDF_COUNT_SHIFT, CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderConfig,
};
use splot_core::write::WriteError;
use splot_encode::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_fuzz::{FuzzInput, malformed_cdf_row};

enum Op {
    Bool(bool),
    Literal(u32, u32),
    Symbol(u8, Vec<i32>, Vec<i32>),
}

fuzz_target!(|data: &[u8]| {
    let &[flags, op_seed, ref rest @ ..] = data else {
        return;
    };
    let mode = [CdfUpdateMode::Disabled, CdfUpdateMode::Enabled][usize::from(flags & 1)];
    let cfg = SymbolEncoderConfig::new()
        .with_cdf_update_mode(mode)
        .with_max_output_bytes(1024)
        .with_max_operations(48 * 32);
    let (mut enc, mut expected, mut input) = (
        SymbolEncoder::with_config(cfg),
        Vec::new(),
        FuzzInput::new(rest),
    );
    for _ in 0..1 + usize::from(op_seed % 48) {
        match input.byte() % 5 {
            0 => {
                let v = input.byte() & 1 != 0;
                enc.write_bool(v).unwrap();
                expected.push(Op::Bool(v));
            }
            1 => {
                let bits = u32::from(input.byte() % 33);
                let mut val =
                    (0..bits.div_ceil(8)).fold(0u32, |a, _| (a << 8) | u32::from(input.byte()));
                if bits < 32 {
                    val &= (1u32 << bits) - 1;
                }
                enc.write_literal(val, bits).unwrap();
                expected.push(Op::Literal(val, bits));
            }
            2 => {
                let n = 2 + usize::from(input.byte() % 7);
                let sym = input.byte() % n as u8;
                let mut cdf = cdf_row(n, &mut input);
                let before = cdf.clone();
                enc.write_symbol(&mut cdf, Symbol::new(sym)).unwrap();
                expected.push(Op::Symbol(sym, before, cdf));
            }
            3 => {
                let mut cdf = malformed_cdf_row(&mut input, 125);
                let before = cdf.clone();
                assert!(
                    matches!(
                        enc.write_symbol(&mut cdf, Symbol::new(0)),
                        Err(WriteError::InvalidSymbolCdf { .. })
                    ) && cdf == before
                );
            }
            _ => {
                let mut cdf = cdf_row(2, &mut input);
                let before = cdf.clone();
                assert!(
                    matches!(
                        enc.write_symbol(&mut cdf, Symbol::new(2)),
                        Err(WriteError::SymbolOutOfRange {
                            symbol: 2,
                            symbols: 2
                        })
                    ) && cdf == before
                );
            }
        }
    }
    let out = enc.finish().unwrap();
    assert!(out.bytes().len() <= 1024);
    let mut dec = SymbolDecoder::with_config(
        out.bytes(),
        SymbolDecoderConfig::new().with_cdf_update_mode(mode),
    )
    .unwrap();
    for op in expected {
        match op {
            Op::Bool(v) => assert_eq!(dec.read_bool().unwrap(), v),
            Op::Literal(v, b) => assert_eq!(dec.read_literal(b).unwrap(), v),
            Op::Symbol(s, mut before, after) => {
                assert_eq!(dec.read_symbol(&mut before).unwrap(), Symbol::new(s));
                assert_eq!(before, after);
            }
        }
    }
    assert_eq!(dec.finish().unwrap().symbol_count, out.symbol_count());
});

fn cdf_row(n: usize, input: &mut FuzzInput<'_>) -> Vec<i32> {
    let mut row = Vec::with_capacity(n + 1);
    match input.byte() % 4 {
        0 => row.resize(n - 1, 32_767),
        1 => row.resize(n - 1, 1),
        _ => {
            row.extend((0..n - 1).map(|_| 1 + i32::from(input.word() % 32_767)));
            row.sort_unstable();
        }
    }
    row.extend([
        i32::from(input.byte() % 125) | i32::from(input.byte() % 33) << CDF_COUNT_SHIFT,
        0,
    ]);
    row
}
