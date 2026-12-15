// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use proptest::prelude::*;
use splot_core::symbol::{
    CDF_PROB_MAX, CdfUpdateMode, MAX_SYMBOLS, SymbolDecoder, SymbolDecoderConfig,
};
use splot_core::tables::conversion::PARA_ADJUSTMENT_LIST;

use super::*;

#[derive(Debug, Clone)]
enum Op {
    Bool(bool),
    Literal { value: u32, bits: u32 },
    Symbol { symbol: u8, cdf: Vec<i32> },
}

#[derive(Debug, Clone)]
enum ExpectedOp {
    Bool(bool),
    Literal {
        value: u32,
        bits: u32,
    },
    Symbol {
        symbol: u8,
        cdf_before: Vec<i32>,
        cdf_after: Vec<i32>,
    },
}

prop_compose! {
    fn literal_op()(bits in 0u32..=32, seed in any::<u32>()) -> Op {
        let value = if bits == 0 {
            0
        } else if bits == u32::BITS {
            seed
        } else {
            seed & ((1u32 << bits) - 1)
        };
        Op::Literal { value, bits }
    }
}

prop_compose! {
    fn symbol_op()(
        n in 2usize..=8,
        symbol_seed in any::<u8>(),
        entries in proptest::collection::vec(1i32..=CDF_PROB_MAX, MAX_SYMBOLS - 1),
        rate in 0usize..PARA_ADJUSTMENT_LIST.len(),
        count in 0i32..=32,
    ) -> Op {
        let mut entries = entries;
        entries.truncate(n - 1);
        entries.sort_unstable();
        let mut cdf = entries;
        cdf.push(rate as i32);
        cdf.push(count);
        Op::Symbol {
            symbol: symbol_seed % n as u8,
            cdf,
        }
    }
}

prop_compose! {
    fn op_strategy()(
        tag in 0u8..3,
        bool_value in any::<bool>(),
        literal in literal_op(),
        symbol in symbol_op(),
    ) -> Op {
        match tag {
            0 => Op::Bool(bool_value),
            1 => literal,
            _ => symbol,
        }
    }
}

proptest! {
    #[test]
    fn symbol_encoder_roundtrips_bounded_operation_stream(
        ops in proptest::collection::vec(op_strategy(), 0..24),
        updates_enabled in any::<bool>(),
    ) {
        let mode = if updates_enabled {
            CdfUpdateMode::Enabled
        } else {
            CdfUpdateMode::Disabled
        };
        let encoder_config = SymbolEncoderConfig::new()
            .with_cdf_update_mode(mode)
            .with_max_output_bytes(512);
        let decoder_config = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
        let mut encoder = SymbolEncoder::with_config(encoder_config);
        let mut expected_ops = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                Op::Bool(value) => {
                    encoder.write_bool(value).unwrap();
                    expected_ops.push(ExpectedOp::Bool(value));
                }
                Op::Literal { value, bits } => {
                    encoder.write_literal(value, bits).unwrap();
                    expected_ops.push(ExpectedOp::Literal { value, bits });
                }
                Op::Symbol { symbol, mut cdf } => {
                    let before = cdf.clone();
                    encoder.write_symbol(&mut cdf, Symbol::new(symbol)).unwrap();
                    expected_ops.push(ExpectedOp::Symbol {
                        symbol,
                        cdf_before: before,
                        cdf_after: cdf,
                    });
                }
            }
        }
        let output = encoder.finish().unwrap();
        prop_assert!(output.bytes().len() <= encoder_config.max_output_bytes());
        let mut decoder = SymbolDecoder::with_config(output.bytes(), decoder_config).unwrap();
        for op in expected_ops {
            match op {
                ExpectedOp::Bool(value) => {
                    prop_assert_eq!(decoder.read_bool().unwrap(), value);
                }
                ExpectedOp::Literal { value, bits } => {
                    prop_assert_eq!(decoder.read_literal(bits).unwrap(), value);
                }
                ExpectedOp::Symbol {
                    symbol,
                    mut cdf_before,
                    cdf_after,
                } => {
                    prop_assert_eq!(
                        decoder.read_symbol(&mut cdf_before).unwrap(),
                        Symbol::new(symbol)
                    );
                    prop_assert_eq!(cdf_before, cdf_after);
                }
            }
        }
        let summary = decoder.finish().unwrap();
        prop_assert_eq!(summary.symbol_count, output.symbol_count());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]
    #[test]
    fn symbol_encoder_roundtrips_long_mixed_streams(
        seed in any::<u64>(),
        updates_enabled in any::<bool>(),
    ) {
        let mode = if updates_enabled {
            CdfUpdateMode::Enabled
        } else {
            CdfUpdateMode::Disabled
        };
        let stream = super::tests::mixed_stream(seed, 100_000, false);
        let output = super::tests::encode_mixed(&stream, mode);
        super::tests::assert_mixed_roundtrip(&stream, mode, &output);
    }

    #[test]
    fn read_unary_matches_bit_loop_at_every_terminator(
        lead in proptest::collection::vec((0u8..4, 0u32..=32), 0..4),
        tail in any::<u32>(),
    ) {
        let mask = |bits: u32| if bits == 32 { u32::MAX } else { (1u32 << bits) - 1 };
        for max_bits in 0..=32u32 {
            for value in 0..=max_bits {
                let mut encoder = SymbolEncoder::new();
                let mut row = [8192u16, 16_384, 24_576, 0, 0];
                for &(symbol, bits) in &lead {
                    encoder.write_symbol_u16(&mut row, Symbol::new(symbol)).unwrap();
                    encoder.write_literal(tail & mask(bits), bits).unwrap();
                }
                encoder.write_unary(value, max_bits).unwrap();
                encoder.write_literal(tail, 32).unwrap();
                let output = encoder.finish().unwrap();
                let mut fast = SymbolDecoder::new(output.bytes()).unwrap();
                let mut oracle = SymbolDecoder::new(output.bytes()).unwrap();
                for decoder in [&mut fast, &mut oracle] {
                    let mut dec_row = [8192u16, 16_384, 24_576, 0, 0];
                    for &(_, bits) in &lead {
                        let _ = decoder.read_symbol_u16(&mut dec_row).unwrap();
                        let _ = decoder.read_literal(bits).unwrap();
                    }
                }
                let mut oracle_val = 0u32;
                while oracle_val < max_bits && !oracle.read_bool().unwrap() {
                    oracle_val += 1;
                }
                prop_assert_eq!(oracle_val, value);
                prop_assert_eq!(fast.read_unary(max_bits).unwrap(), value);
                prop_assert_eq!(fast.read_literal(32).unwrap(), tail);
            }
        }
    }
}
