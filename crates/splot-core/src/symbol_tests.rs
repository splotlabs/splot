// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::tables::conversion::PROB_INC;
fn adapt_default_row_to_equal_adjacent() -> ([i32; 8], usize) {
    let mut cdf = crate::tables::cdf::DEFAULT_CCTX_TYPE_CDF.map(i32::from);
    let n = cdf.len() - 1;
    for _ in 0..512 {
        let shape = trusted_cdf_shape(&cdf).unwrap();
        update_cdf(&mut cdf, shape, 0);
        if (1..n - 1).any(|i| cdf[i] == cdf[i - 1]) {
            break;
        }
    }
    (cdf, n)
}
#[test]
fn init_finish_checkpoint_and_literal_basics() {
    use SymbolDecoderErrorKind as K;
    for (buf, bits, max_bits) in [
        (&[][..], 0, -15),
        (&[0x80][..], 8, -7),
        (&[0x80, 0x00][..], 15, 1),
    ] {
        let d = SymbolDecoder::new(buf).unwrap();
        assert_eq!(
            (d.consumed_bits().get(), d.symbol_max_bits()),
            (bits, max_bits)
        );
    }
    let (mut d, mut exp) = (SymbolDecoder::new(&[0xA5; 16]).unwrap(), 8 * 16i64 - 15);
    for w in [7, 32, 1, 19, 32, 32, 32, 13] {
        d.read_literal(w).unwrap();
        exp -= i64::from(w);
        assert_eq!(d.symbol_max_bits(), exp);
    }
    assert!(exp < 0);
    for (buf, consumed, pad_end) in [(&[0x80u8][..], 8, 8), (&[0x80, 0x00][..], 16, 16)] {
        let s = SymbolDecoder::new(buf).unwrap().finish().unwrap();
        assert_eq!(
            (
                s.consumed_bits.get(),
                s.trailing_bit_position.get(),
                s.padding_end_position.get()
            ),
            (consumed, 0, pad_end)
        );
    }
    for (buf, exp_k) in [
        (
            &[][..],
            K::SymbolMaxBitsTooSmall {
                symbol_max_bits: -15,
            },
        ),
        (&[0x00][..], K::MissingTrailingOneBit),
        (&[0xA0][..], K::NonZeroPaddingBit),
    ] {
        assert!(
            matches!(SymbolDecoder::new(buf).unwrap().finish(), Err(Error::InvalidSymbolDecoderState { kind, .. }) if kind == exp_k)
        );
    }
    let mut d = SymbolDecoder::new(&[0x81]).unwrap();
    for _ in 0..7 {
        let _ = d.read_bool().unwrap();
    }
    assert_eq!(
        (
            d.symbol_max_bits(),
            d.finish().unwrap().trailing_bit_position.get()
        ),
        (-14, 7)
    );
    assert!(SymbolDecoder::new(&[0x80, 0]).unwrap().read_bool().unwrap());
    let mut lit = SymbolDecoder::new(&[0xB0, 0]).unwrap();
    assert_eq!(
        (lit.read_literal(4).unwrap(), lit.symbol_count()),
        (0b1011, 4)
    );
    assert!(
        matches!(
            lit.read_literal(33),
            Err(Error::InvalidSymbolDecoderState {
                kind: K::LiteralWidthTooLarge {
                    requested: 33,
                    max: 32
                },
                ..
            })
        ) && lit.symbol_count() == 4
    );
    let mut cp_dec = SymbolDecoder::new(&[0x00, 0x80]).unwrap();
    let init = cp_dec.checkpoint();
    assert_eq!(
        (
            init.consumed_bits,
            init.symbol_count,
            init.symbol_max_bits,
            init.symbol_value,
            init.symbol_range
        ),
        (
            cp_dec.consumed_bits(),
            0,
            cp_dec.symbol_max_bits(),
            cp_dec.symbol_value(),
            SYMBOL_RANGE_INIT
        )
    );
    let mut cdf = [16_384, 0, 0];
    cp_dec.read_symbol(&mut cdf).unwrap();
    let cp = cp_dec.checkpoint();
    assert_eq!(
        (
            cp.consumed_bits,
            cp.symbol_count,
            cp.symbol_max_bits,
            cp.symbol_value,
            cp.symbol_range
        ),
        (
            cp_dec.consumed_bits(),
            1,
            cp_dec.symbol_max_bits(),
            cp_dec.symbol_value(),
            cp_dec.range()
        )
    );
    assert!(cp != init && EC_PROB_SHIFT == 7);
}
#[test]
fn unary_and_literal_chunks_match_one_bit_loop_and_range_guard() {
    let payloads = [
        [0xA7, 0x39, 0xC1, 0x5E, 0x82, 0x44, 0x19, 0xD0],
        [0x12, 0xF4, 0x67, 0x88, 0x9A, 0xBC, 0xDE, 0xF0],
        [0xFF, 0x00, 0x81, 0x7E, 0x42, 0x24, 0x18, 0x80],
    ];
    let prime = |d: &mut SymbolDecoder<'_>| {
        let mut cdf = [8192, 16_384, 24_576, 0, 0];
        let _ = (
            d.read_symbol(&mut cdf).unwrap(),
            d.read_literal(3).unwrap(),
            d.read_bool().unwrap(),
        );
    };
    for payload in payloads {
        for max_bits in [1, 5, 6, 21, 32] {
            let (mut a, mut b) = (
                SymbolDecoder::new(&payload).unwrap(),
                SymbolDecoder::new(&payload).unwrap(),
            );
            prime(&mut a);
            prime(&mut b);
            let mut ref_v = 0;
            for _ in 0..max_bits {
                if b.read_literal(1).unwrap() == 0 {
                    ref_v += 1;
                } else {
                    break;
                }
            }
            assert_eq!(
                (a.read_unary(max_bits).unwrap(), a.checkpoint()),
                (ref_v, b.checkpoint())
            );
        }
        for width in [2, 3, 6, 7, 8, 9, 16, 21, 32] {
            let (mut a, mut b) = (
                SymbolDecoder::new(&payload).unwrap(),
                SymbolDecoder::new(&payload).unwrap(),
            );
            prime(&mut a);
            prime(&mut b);
            let ref_v = (0..width).fold(0, |acc, _| (acc << 1) | b.read_literal(1).unwrap());
            assert_eq!(
                (a.read_literal(width).unwrap(), a.checkpoint()),
                (ref_v, b.checkpoint())
            );
        }
    }
    let hi = SYMBOL_RANGE_INIT << 16;
    for (dif, range_hi) in [(u64::from(hi) << 32, hi), (0, 0)] {
        let mut d = SymbolDecoder::new(&[0x80, 0x00]).unwrap();
        (d.dif, d.range_hi) = (dif, range_hi);
        assert!(matches!(
            d.read_unary(6),
            Err(Error::InvalidSymbolDecoderState {
                kind: SymbolDecoderErrorKind::InvalidArithmeticRange,
                ..
            })
        ));
    }
}
#[test]
fn read_symbol_thresholds_updates_validation_and_arities() {
    use SymbolCdfErrorKind as E;
    let disabled = SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled);
    let cdf4 = [8192, 16_384, 24_576, 0, 0];
    for (data, expected) in [
        ([0x00, 0x00], 0),
        ([0x63, 0xBE], 1),
        ([0xB1, 0xDE], 2),
        ([0xFF, 0xFF], 3),
    ] {
        let mut row = cdf4;
        let mut decoder = SymbolDecoder::with_config(&data, disabled).unwrap();
        assert_eq!(
            (decoder.read_symbol(&mut row).unwrap().get(), row),
            (expected, cdf4)
        );
    }
    let (mut d, mut bin) = (SymbolDecoder::new(&[0x00, 0x80]).unwrap(), [16_384, 0, 0]);
    assert_eq!(
        (
            d.read_symbol(&mut bin).unwrap().get(),
            d.symbol_count(),
            bin[1]
        ),
        (0, 1, 1 << CDF_COUNT_SHIFT)
    );
    assert!(bin[0] > 16_384);
    let mut row = cdf4;
    assert_eq!(
        SymbolDecoder::new(&[0xFF, 0xFF])
            .unwrap()
            .read_symbol(&mut row)
            .unwrap()
            .get(),
        3
    );
    assert_eq!(row, [7936, 15_872, 23_808, 1 << CDF_COUNT_SHIFT, 0]);
    let mut bin_dis = [16_384, 0, 0];
    let mut d = SymbolDecoder::with_config(&[0x80, 0x00], disabled).unwrap();
    assert_eq!(
        (d.read_symbol(&mut bin_dis).unwrap().get(), bin_dis),
        (1, [16_384, 0, 0])
    );
    let mut capped = [16_384, 32 << CDF_COUNT_SHIFT, 0];
    SymbolDecoder::new(&[0x00, 0x80])
        .unwrap()
        .read_symbol(&mut capped)
        .unwrap();
    assert_eq!(capped[1], 32 << CDF_COUNT_SHIFT);
    for (rate_index, count, expected) in [
        (6usize, 0, [7936i32, 16_896, 24_832, 6 + (1 << 7), 0]),
        (6, 16, [7936, 16_896, 24_832, 6 + (17 << 7), 0]),
        (6, 32, [8064, 16_640, 24_704, 6 + (32 << 7), 0]),
        (50, 0, [7168, 18_432, 25_600, 50 + (1 << 7), 0]),
        (3, 32, [8160, 16_448, 24_608, 3 + (32 << 7), 0]),
    ] {
        let mut c = [8192, 16_384, 24_576, (rate_index as i32) + (count << 7), 0];
        update_cdf(
            &mut c,
            CdfShape {
                n: 4,
                rate_index,
                count,
            },
            1,
        );
        assert_eq!(c, expected);
    }
    let mut min_rate = [16_384, 50, 0];
    update_cdf(
        &mut min_rate,
        CdfShape {
            n: 2,
            rate_index: 50,
            count: 0,
        },
        1,
    );
    assert_eq!(min_rate, [12_288, 50 + (1 << 7), 0]);
    let invalid: [(&[i32], E); 5] = [
        (&[1, 0], E::UnsupportedLength { len: 2 }),
        (
            &[-1, 0, 0],
            E::ProbabilityOutOfRange {
                index: 0,
                value: -1,
            },
        ),
        (
            &[100, 99, 0, 0],
            E::DecreasingCumulative {
                previous_index: 0,
                index: 1,
            },
        ),
        (
            &[16_384, 125, 0],
            E::AdaptationRateOutOfRange {
                index: 1,
                value: 125,
            },
        ),
        (
            &[16_384, 33 << 7, 0],
            E::CountOutOfRange {
                index: 1,
                value: 33,
            },
        ),
    ];
    for (bad, expected) in invalid {
        let (mut dec, mut c) = (SymbolDecoder::new(&[0x00, 0x80]).unwrap(), bad.to_vec());
        assert!(
            matches!(dec.read_symbol(&mut c), Err(Error::InvalidSymbolCdf { kind, .. }) if kind == expected)
        );
        assert_eq!((c.as_slice(), dec.symbol_count()), (bad, 0));
    }
    for n in MIN_SYMBOLS..=MAX_SYMBOLS {
        assert_eq!(PROB_INC[n - 2][n - 1], 0);
        let step = CDF_PROB_SCALE as i32 / n as i32;
        let mut row = vec![0i32; n + 1];
        for (i, e) in row.iter_mut().take(n - 1).enumerate() {
            *e = step * (i as i32 + 1);
        }
        for (buf, exp) in [([0x00, 0x00], 0usize), ([0xFF, 0xFF], n - 1)] {
            let mut r = row.clone();
            let mut d = SymbolDecoder::with_config(&buf, disabled).unwrap();
            assert_eq!(d.read_symbol(&mut r).unwrap().get() as usize, exp);
            assert_eq!(r, row);
        }
        let data: [u8; 512] = core::array::from_fn(|i| (i * 117 + ((i * i) >> 3)) as u8);
        let mut narrow: Vec<_> = row.iter().map(|&v| v as u16).collect();
        let mut scalar = SymbolDecoder::new(&data).unwrap();
        let config =
            SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
        let mut trusted = SymbolDecoder::with_config(&data, config).unwrap();
        for _ in 0..512 {
            let sym = u32::from(scalar.read_symbol(&mut row).unwrap().get());
            assert_eq!(trusted.read_trusted_row(&mut narrow), Some(sym));
            assert_eq!(trusted.checkpoint(), scalar.checkpoint());
            assert!(
                narrow
                    .iter()
                    .copied()
                    .map(i32::from)
                    .eq(row.iter().copied())
            );
        }
    }
}
#[test]
fn equal_adjacent_adaptation_determinism_trusted_and_rate_tables() {
    let disabled = SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled);
    let eq_row = [16_384, 16_384, 24_576, 0, 0];
    for (data, expected) in [
        ([0x00u8, 0x00], 0u8),
        ([0x7F, 0x40], 1),
        ([0x7F, 0x80], 2),
        ([0xBF, 0xC0], 3),
    ] {
        let (mut d, mut c) = (SymbolDecoder::with_config(&data, disabled).unwrap(), eq_row);
        assert_eq!(
            (d.read_symbol(&mut c).unwrap().get(), c, d.symbol_count()),
            (expected, eq_row, 1)
        );
    }
    let (mut adapted, n) = adapt_default_row_to_equal_adjacent();
    assert!(
        (1..n - 1).any(|i| adapted[i] == adapted[i - 1])
            && adapted[..n - 1]
                .iter()
                .all(|&v| (1..=CDF_PROB_MAX).contains(&v))
    );
    let mut d = SymbolDecoder::with_config(&[0xFF, 0xFF], disabled).unwrap();
    assert!(usize::from(d.read_symbol(&mut adapted).unwrap().get()) < n && d.symbol_count() == 1);
    let decode_run = || {
        let (mut dec, mut row) = (
            SymbolDecoder::new(&[0x5A, 0xC3]).unwrap(),
            [10_922, 21_844, 0, 0],
        );
        let syms: Vec<u8> = (0..20)
            .map(|_| dec.read_symbol(&mut row).unwrap().get())
            .collect();
        assert!(syms.iter().all(|&s| (s as usize) < 3));
        (syms, dec.symbol_max_bits())
    };
    let (r1, r2) = (decode_run(), decode_run());
    assert!(r1 == r2 && r1.1 < 0);
    let trusted = SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
    for mut row in [[0, 16_384, 32_768, 0, 0], [1, 1, 32_767, 0, 0]] {
        let mut scalar = SymbolDecoder::with_config(&[0; 8], trusted).unwrap();
        let mut fast = scalar.clone();
        let expected = scalar.read_symbol(&mut row.map(i32::from)).unwrap();
        assert_eq!(fast.read_trusted(&mut row), u32::from(expected.get()));
        assert_eq!(fast.checkpoint(), scalar.checkpoint());
    }
    for mut bad in [
        vec![100_000, 0, 5],
        vec![-1, 0, 0],
        vec![i32::MIN, i32::MAX, 3, i32::MAX],
    ] {
        let _ = SymbolDecoder::with_config(&[0xAA, 0x55], trusted)
            .unwrap()
            .read_symbol(&mut bad);
    }
    for (index, rates) in PARA_ADJUSTMENT_LIST.iter().enumerate() {
        for count in 0..=MAX_CDF_COUNT {
            let state = (index as i32 | count << CDF_COUNT_SHIFT) as u16;
            let ti = if count > 31 {
                2
            } else {
                usize::from(count > 15)
            };
            let rate = 3 + ti as i32 + rates[ti];
            let next = (index as i32 | (count + i32::from(count < 32)) << CDF_COUNT_SHIFT) as u16;
            for (entry, term) in [(trusted_rate::<3>(state), 1), (trusted_rate::<4>(state), 2)] {
                assert_eq!(
                    ((entry & RATE_BITS) as i32, counted(state, entry)),
                    (rate + term, next)
                );
            }
        }
    }
    for state in 0..=u16::MAX {
        let masked = usize::from(state) & ((1 << (CDF_COUNT_SHIFT + 6)) - 1);
        let index = masked & RATE_INDEX_MASK as usize;
        let list = if index < PARA_ADJUSTMENT_LIST.len() {
            index
        } else {
            0
        };
        let count = masked >> CDF_COUNT_SHIFT;
        let ti = if count > 31 {
            2
        } else {
            usize::from(count > 15)
        };
        let base = 3 + ti as i32 + PARA_ADJUSTMENT_LIST[list][ti];
        let inc = u32::from(count < 32) << CDF_COUNT_SHIFT;
        assert_eq!(
            (trusted_rate::<2>(state), trusted_rate::<4>(state)),
            ((base + 1) as u32 | inc, (base + 2) as u32 | inc)
        );
    }
}
#[cfg(all(target_arch = "x86_64", not(target_feature = "popcnt")))]
#[test]
fn lane_bits_count_like_count_ones() {
    for bits in 0..=0xffu64 {
        assert_eq!(bits_set(bits), bits.count_ones(), "{bits:#x}");
    }
}
#[path = "symbol_kernel_tests.rs"]
mod kernels;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_cdf() {
    kernels::rows();
}
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_trusted_cdf() {
    kernels::reads();
}
