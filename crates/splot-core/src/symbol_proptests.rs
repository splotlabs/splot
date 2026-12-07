// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use proptest::prelude::*;

proptest! {
    #[test]
    fn symbol_decoder_never_panics(
        data in proptest::collection::vec(any::<u8>(), 0..64),
        literal_width in 0u32..40,
        count in 0i32..=32,
    ) {
        let mut decoder = SymbolDecoder::new(&data).unwrap();
        let _ = decoder.read_bool();
        let _ = decoder.read_literal(literal_width);
        let mut cdf = [8192, 16_384, 24_576, count << CDF_COUNT_SHIFT, 0];
        let _ = decoder.read_symbol(&mut cdf);
        let _ = decoder.finish();
    }
    #[test]
    fn read_symbol_random_valid_cdf_preserves_invariants(
        n in MIN_SYMBOLS..=MAX_SYMBOLS,
        gaps in proptest::collection::vec(1i32..=4000, MAX_SYMBOLS - 1),
        rate_index in 0usize..PARA_ADJUSTMENT_LIST.len(),
        count in 0i32..=MAX_CDF_COUNT,
        data in proptest::collection::vec(any::<u8>(), 2..16),
        update_enabled in any::<bool>(),
    ) {
        let mut row = vec![0i32; n + 1];
        let mut acc = 0i32;
        for (entry, gap) in row.iter_mut().take(n - 1).zip(gaps.iter()) {
            acc += *gap; // gap >= 1 keeps the cumulative values strictly increasing
            *entry = acc; // bounded by (MAX_SYMBOLS - 1) * 4000 < CDF_PROB_MAX
        }
        row[n - 1] = rate_index as i32 | count << CDF_COUNT_SHIFT;
        let config = SymbolDecoderConfig::new().with_cdf_update_mode(if update_enabled {
            CdfUpdateMode::Enabled
        } else {
            CdfUpdateMode::Disabled
        });
        let before = row.clone();
        let mut first = SymbolDecoder::with_config(&data, config).unwrap();
        let mut first_row = row.clone();
        let first_symbol = first.read_symbol(&mut first_row).unwrap();
        prop_assert!((first_symbol.get() as usize) < n);
        let mut second = SymbolDecoder::with_config(&data, config).unwrap();
        let mut second_row = row.clone();
        let second_symbol = second.read_symbol(&mut second_row).unwrap();
        prop_assert_eq!(first_symbol, second_symbol);
        prop_assert_eq!(&first_row, &second_row);
        if update_enabled {
            for value in first_row.iter().take(n - 1) {
                prop_assert!(*value >= 1 && *value <= CDF_PROB_MAX);
            }
            prop_assert!(first_row[n - 1] >> CDF_COUNT_SHIFT <= MAX_CDF_COUNT);
        } else {
            prop_assert_eq!(&first_row, &before);
        }
    }
    #[test]
    fn compact_rows_decode_and_adapt_like_i32_rows(
        n in MIN_SYMBOLS..=MAX_SYMBOLS,
        mut probs in proptest::collection::vec(0i32..=CDF_PROB_SCALE as i32, MAX_SYMBOLS - 1),
        rate_index in 0usize..PARA_ADJUSTMENT_LIST.len(),
        count in 0i32..=MAX_CDF_COUNT,
        data in proptest::collection::vec(any::<u8>(), 2..16),
    ) {
        probs[..n - 1].sort_unstable();
        let mut row = vec![0i32; n + 1];
        row[..n - 1].copy_from_slice(&probs[..n - 1]);
        row[n - 1] = rate_index as i32 | count << CDF_COUNT_SHIFT;
        let mut compact: Vec<u16> = row.iter().map(|&value| value as u16).collect();
        let trusted = SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
        let mut wide = SymbolDecoder::with_config(&data, trusted).unwrap();
        let wide_symbol = wide.read_symbol(&mut row);
        let mut narrow = SymbolDecoder::with_config(&data, trusted).unwrap();
        let narrow_symbol = narrow.read_symbol_u16(&mut compact);
        prop_assert_eq!(wide_symbol.is_ok(), narrow_symbol.is_ok());
        if let (Ok(wide_symbol), Ok(narrow_symbol)) = (wide_symbol, narrow_symbol) {
            prop_assert_eq!(wide_symbol, narrow_symbol);
            let widened: Vec<i32> = compact.iter().map(|&value| i32::from(value)).collect();
            prop_assert_eq!(widened, row);
        }
    }
    #[test]
    fn trusted_cdf_rows_match_validated_decoding(
        n in MIN_SYMBOLS..=MAX_SYMBOLS,
        gaps in proptest::collection::vec(1i32..=4000, MAX_SYMBOLS - 1),
        rate_index in 0usize..PARA_ADJUSTMENT_LIST.len(),
        count in 0i32..=MAX_CDF_COUNT,
        data in proptest::collection::vec(any::<u8>(), 2..16),
    ) {
        let mut row = vec![0i32; n + 1];
        let mut acc = 0i32;
        for (entry, gap) in row.iter_mut().take(n - 1).zip(gaps.iter()) {
            acc += *gap;
            *entry = acc;
        }
        row[n - 1] = rate_index as i32 | count << CDF_COUNT_SHIFT;
        let trusted_config =
            SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
        let mut validated = SymbolDecoder::new(&data).unwrap();
        let mut validated_row = row.clone();
        let validated_symbol = validated.read_symbol(&mut validated_row).unwrap();
        let mut trusted = SymbolDecoder::with_config(&data, trusted_config).unwrap();
        let mut trusted_row = row.clone();
        let trusted_symbol = trusted.read_symbol(&mut trusted_row).unwrap();
        prop_assert_eq!(validated_symbol, trusted_symbol);
        prop_assert_eq!(&validated_row, &trusted_row);
        prop_assert_eq!(validated.checkpoint(), trusted.checkpoint());
    }
    #[test]
    fn read_trusted_matches_checked_reads(
        n in MIN_SYMBOLS..=MAX_SYMBOLS,
        gaps in proptest::collection::vec(1u16..=4000, MAX_SYMBOLS - 1),
        rate_index in 0u16..PARA_ADJUSTMENT_LIST.len() as u16,
        count in 0u16..=MAX_CDF_COUNT as u16,
        update in any::<bool>(),
        validated in any::<bool>(),
        data in proptest::collection::vec(any::<u8>(), 2..24),
    ) {
        let mut row = [0u16; MAX_SYMBOLS + 1];
        let mut acc = 0u16;
        for (entry, gap) in row.iter_mut().take(n - 1).zip(&gaps) {
            acc += gap;
            *entry = acc;
        }
        row[n - 1] = rate_index | count << CDF_COUNT_SHIFT;
        let mode = if update { CdfUpdateMode::Enabled } else { CdfUpdateMode::Disabled };
        let config = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
        let mut checked = SymbolDecoder::with_config(&data, config).unwrap();
        let row_config = config.with_cdf_validation_mode(CdfValidationMode::Trusted);
        let typed_config = if validated { config } else { row_config };
        let mut trusted = SymbolDecoder::with_config(&data, typed_config).unwrap();
        let mut row_reader = SymbolDecoder::with_config(&data, row_config).unwrap();
        let (mut checked_row, mut trusted_row, mut sliced_row) = (row, row, row);
        prop_assert_eq!(checked.read_trusted_row(&mut sliced_row[..=n]), None);
        for _ in 0..12 {
            let expected = checked.read_symbol_u16(&mut checked_row[..=n]).unwrap();
            let got = match n {
                2 => trusted_read::<3>(&mut trusted, &mut trusted_row),
                3 => trusted_read::<4>(&mut trusted, &mut trusted_row),
                4 => trusted_read::<5>(&mut trusted, &mut trusted_row),
                5 => trusted_read::<6>(&mut trusted, &mut trusted_row),
                6 => trusted_read::<7>(&mut trusted, &mut trusted_row),
                7 => trusted_read::<8>(&mut trusted, &mut trusted_row),
                _ => trusted_read::<9>(&mut trusted, &mut trusted_row),
            };
            prop_assert_eq!(u32::from(expected.get()), got);
            prop_assert_eq!(checked_row, trusted_row);
            prop_assert_eq!(checked.checkpoint(), trusted.checkpoint());
            prop_assert_eq!(row_reader.read_trusted_row(&mut sliced_row[..=n]), Some(got));
            prop_assert_eq!(sliced_row, trusted_row);
            prop_assert_eq!(row_reader.checkpoint(), trusted.checkpoint());
        }
    }
    #[test]
    fn read_bool_trusted_matches_read_literal(
        data in proptest::collection::vec(any::<u8>(), 2..24),
        skew in 0usize..8,
    ) {
        let mut checked = SymbolDecoder::new(&data).unwrap();
        let mut trusted = SymbolDecoder::new(&data).unwrap();
        let mut row = [16384u16, 0, 0];
        for step in 0..40 {
            if step % 8 == skew {
                checked.read_symbol_u16(&mut row.clone()).unwrap();
                trusted.read_symbol_u16(&mut row).unwrap();
            }
            prop_assert_eq!(checked.read_literal(1).unwrap() != 0, trusted.read_bool_trusted());
            prop_assert_eq!(checked.checkpoint(), trusted.checkpoint());
        }
    }
    #[test]
    fn bypass_run_matches_read_literal(
        data in proptest::collection::vec(any::<u8>(), 2..40),
        runs in proptest::collection::vec(0usize..70, 1..5),
    ) {
        let mut checked = SymbolDecoder::new(&data).unwrap();
        let mut bulk = SymbolDecoder::new(&data).unwrap();
        let (mut checked_row, mut bulk_row) = ([12000u16, 0, 0], [12000u16, 0, 0]);
        for len in runs {
            checked.read_symbol_u16(&mut checked_row).unwrap();
            bulk.read_symbol_u16(&mut bulk_row).unwrap();
            let mut run = bulk.bypass_run();
            for _ in 0..len {
                prop_assert_eq!(checked.read_literal(1).unwrap() != 0, bulk.read_bool_in(&mut run));
            }
            bulk.end_bypass_run(run);
            prop_assert_eq!(checked.checkpoint(), bulk.checkpoint());
        }
    }
    #[test]
    fn read_trusted_never_panics_on_hostile_rows(
        mut row in proptest::array::uniform6(any::<u16>()),
        data in proptest::collection::vec(any::<u8>(), 2..16),
    ) {
        let mut decoder = SymbolDecoder::new(&data).unwrap();
        for _ in 0..8 {
            prop_assert!(decoder.read_trusted(&mut row) < 5);
        }
    }
    #[test]
    fn trusted_mode_survives_hostile_probability_entries(
        n in MIN_SYMBOLS..=MAX_SYMBOLS,
        rate_index in 0usize..PARA_ADJUSTMENT_LIST.len(),
        probs in proptest::collection::vec(any::<i32>(), MAX_SYMBOLS - 1),
        count in any::<i32>(),
        data in proptest::collection::vec(any::<u8>(), 2..16),
    ) {
        let mut row = vec![0i32; n + 1];
        row[..n - 1].copy_from_slice(&probs[..n - 1]);
        row[n - 1] = rate_index as i32 | count << CDF_COUNT_SHIFT;
        let trusted_config =
            SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
        let mut decoder = SymbolDecoder::with_config(&data, trusted_config).unwrap();
        match decoder.read_symbol(&mut row) {
            Ok(symbol) => prop_assert!(usize::from(symbol.get()) < n),
            Err(
                Error::InvalidSymbolCdf { .. }
                | Error::InvalidSymbolDecoderState { .. }
                | Error::UnexpectedEof { .. },
            ) => {}
            Err(other) => prop_assert!(false, "unexpected error kind: {other:?}"),
        }
    }
    #[test]
    fn scaled_bypass_value_matches_per_bit_reference(
        data in proptest::collection::vec(any::<u8>(), 2..16),
        advance in 0u32..=32,
        bits in 0u32..=MAX_LITERAL_BITS,
    ) {
        let mut decoder = SymbolDecoder::new(&data).unwrap();
        let _ = decoder.read_literal(advance);
        let checkpoint = decoder.checkpoint();
        let num_bits = decoder
            .symbol_max_bits()
            .clamp(0, i64::from(bits)) as u32;
        let start = checkpoint.consumed_bits.get();
        let mut value = 0u64;
        for offset in 0..num_bits {
            value = (value << 1)
                | u64::from(decoder.bit_at(start + u64::from(offset)).unwrap_or(0));
        }
        let reference = (u64::from(checkpoint.symbol_value) << bits)
            | ((value << (bits - num_bits)) ^ mask_for_bits(bits));
        prop_assert_eq!(decoder.scaled_bypass_value(bits), reference);
        prop_assert_eq!(decoder.checkpoint(), checkpoint);
    }
    #[test]
    fn read_symbol_never_panics_on_arbitrary_cdf_rows(
        data in proptest::collection::vec(any::<u8>(), 0..64),
        row in proptest::collection::vec(any::<i32>(), 0..12),
    ) {
        let mut decoder = SymbolDecoder::new(&data).unwrap();
        let mut cdf = row;
        match decoder.read_symbol(&mut cdf) {
            Ok(symbol) => prop_assert!(usize::from(symbol.get()) < cdf.len().saturating_sub(1)),
            Err(
                Error::InvalidSymbolCdf { .. }
                | Error::InvalidSymbolDecoderState { .. }
                | Error::UnexpectedEof { .. },
            ) => {}
            Err(other) => prop_assert!(false, "unexpected error kind: {other:?}"),
        }
    }
}

fn read_unary_bit_loop(decoder: &mut SymbolDecoder<'_>, max_bits: u32) -> (u32, u32) {
    let mut split = u64::from(decoder.range()) << max_bits;
    let mut scaled_value = decoder.scaled_bypass_value(max_bits);
    let mut value = 0;
    let mut consumed = 0;
    for _ in 0..max_bits {
        split >>= 1;
        consumed += 1;
        if scaled_value < split {
            break;
        }
        scaled_value -= split;
        value += 1;
    }
    let symbol_value = u32::try_from(scaled_value >> (max_bits - consumed)).unwrap();
    decoder.advance_bypass(consumed, symbol_value);
    decoder.count_symbols(u64::from(consumed));
    (value, consumed)
}

fn arithmetic_state(decoder: &SymbolDecoder<'_>) -> (u64, i32, u64, u32, u64) {
    (
        decoder.dif,
        decoder.buffered,
        decoder.fed_bits,
        decoder.range_hi,
        decoder.frame_symbol_count,
    )
}

fn prime_unary_decoder(decoder: &mut SymbolDecoder<'_>, lead: &[(u8, u32)]) {
    let mut row = [8192u16, 16_384, 24_576, 0, 0];
    for &(_, bits) in lead {
        decoder.read_symbol_u16(&mut row).unwrap();
        decoder.read_literal(bits).unwrap();
    }
}

proptest! {
    #[test]
    fn read_unary_matches_bit_loop_at_every_terminator(
        lead in proptest::collection::vec((0u8..4, 0u32..=32), 0..4),
        tail in any::<u32>(),
    ) {
        for max_bits in 0..=MAX_LITERAL_BITS {
            for value in 0..=max_bits {
                let mut encoder = crate::symbol_encoder::SymbolEncoder::new();
                let mut row = [8192u16, 16_384, 24_576, 0, 0];
                for &(symbol, bits) in &lead {
                    encoder.write_symbol_u16(&mut row, Symbol::new(symbol)).unwrap();
                    encoder.write_literal(tail & mask_for_bits(bits) as u32, bits).unwrap();
                }
                encoder.write_unary(value, max_bits).unwrap();
                encoder.write_literal(tail, 32).unwrap();
                let output = encoder.finish().unwrap();
                let mut fast = SymbolDecoder::new(output.bytes()).unwrap();
                let mut oracle = SymbolDecoder::new(output.bytes()).unwrap();
                prime_unary_decoder(&mut fast, &lead);
                prime_unary_decoder(&mut oracle, &lead);
                let (oracle_value, consumed) = read_unary_bit_loop(&mut oracle, max_bits);
                prop_assert_eq!(oracle_value, value);
                prop_assert_eq!(consumed, (value + 1).min(max_bits));
                prop_assert_eq!(fast.read_unary(max_bits).unwrap(), value);
                prop_assert_eq!(arithmetic_state(&fast), arithmetic_state(&oracle));
                prop_assert_eq!(fast.read_literal(32).unwrap(), tail);
            }
        }
    }
    #[test]
    fn read_unary_matches_bit_loop_on_arbitrary_payloads(
        data in proptest::collection::vec(any::<u8>(), 0..24),
        lead in proptest::collection::vec((0u8..4, 0u32..=32), 0..4),
        widths in proptest::collection::vec(0u32..=MAX_LITERAL_BITS, 1..12),
    ) {
        let mut fast = SymbolDecoder::new(&data).unwrap();
        let mut oracle = SymbolDecoder::new(&data).unwrap();
        prime_unary_decoder(&mut fast, &lead);
        prime_unary_decoder(&mut oracle, &lead);
        for max_bits in widths {
            let (value, _) = read_unary_bit_loop(&mut oracle, max_bits);
            prop_assert_eq!(fast.read_unary(max_bits).unwrap(), value);
            prop_assert_eq!(arithmetic_state(&fast), arithmetic_state(&oracle));
        }
    }
}

fn trusted_read<const L: usize>(
    decoder: &mut SymbolDecoder<'_>,
    row: &mut [u16; MAX_SYMBOLS + 1],
) -> u32 {
    match row.first_chunk_mut::<L>() {
        Some(prefix) => decoder.read_trusted(prefix),
        None => u32::MAX,
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn word_and_lane_read<const N: usize>(
    token: LaneToken,
    (word, word_row): (&mut SymbolDecoder<'_>, &mut [u16]),
    (lane, lane_row): (&mut SymbolDecoder<'_>, &mut [u16]),
    update: bool,
) -> (u32, u32) {
    word.ensure_buffered(15);
    let initial = row_word::<N>(word_row);
    let from_word = word.read_trusted_word::<N>(word_row, initial, update).0;
    lane.ensure_buffered(15);
    let value = (lane.dif >> SV_SHIFT) as u32;
    let from_lanes = lane.read_trusted_lanes::<N>(token, lane_row, value, update);
    (from_word, from_lanes)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn word_and_lane_read_n(
    n: usize,
    token: LaneToken,
    word: (&mut SymbolDecoder<'_>, &mut [u16]),
    lane: (&mut SymbolDecoder<'_>, &mut [u16]),
    update: bool,
) -> (u32, u32) {
    match n {
        3 => word_and_lane_read::<3>(token, word, lane, update),
        4 => word_and_lane_read::<4>(token, word, lane, update),
        5 => word_and_lane_read::<5>(token, word, lane, update),
        _ => word_and_lane_read::<6>(token, word, lane, update),
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
proptest! {
    #[test]
    fn trusted_word_and_lane_paths_match(
        n in 3usize..=6,
        gaps in proptest::collection::vec(prop_oneof![Just(0u32), 1u32..=20_000], MAX_SYMBOLS - 1),
        rate_index in 0u16..PARA_ADJUSTMENT_LIST.len() as u16,
        count in 0u16..=MAX_CDF_COUNT as u16,
        update in any::<bool>(),
        data in proptest::collection::vec(any::<u8>(), 2..24),
    ) {
        let Some(token) = lane_token() else {
            return Ok(());
        };
        let mut row = [0u16; MAX_SYMBOLS + 1];
        let mut acc = 0u32;
        for (entry, gap) in row.iter_mut().take(n - 1).zip(&gaps) {
            acc = (acc + gap).min(CDF_PROB_SCALE);
            *entry = acc as u16;
        }
        row[n - 1] = rate_index | count << CDF_COUNT_SHIFT;
        let (mut word_row, mut lane_row) = (row, row);
        let mut word = SymbolDecoder::new(&data).unwrap();
        let mut lane = SymbolDecoder::new(&data).unwrap();
        for _ in 0..12 {
            let (from_word, from_lanes) = word_and_lane_read_n(
                n,
                token,
                (&mut word, &mut word_row[..=n]),
                (&mut lane, &mut lane_row[..=n]),
                update,
            );
            prop_assert_eq!(from_word, from_lanes);
            prop_assert_eq!(word_row, lane_row);
            prop_assert_eq!(word.checkpoint(), lane.checkpoint());
        }
    }
    #[test]
    fn trusted_word_and_lane_paths_survive_hostile_rows(
        n in 3usize..=6,
        row in proptest::array::uniform9(any::<u16>()),
        update in any::<bool>(),
        data in proptest::collection::vec(any::<u8>(), 2..16),
    ) {
        let Some(token) = lane_token() else {
            return Ok(());
        };
        let (mut word_row, mut lane_row) = (row, row);
        let mut word = SymbolDecoder::new(&data).unwrap();
        let mut lane = SymbolDecoder::new(&data).unwrap();
        for _ in 0..8 {
            let (from_word, from_lanes) = word_and_lane_read_n(
                n,
                token,
                (&mut word, &mut word_row[..=n]),
                (&mut lane, &mut lane_row[..=n]),
                update,
            );
            prop_assert!((from_word as usize) < n && (from_lanes as usize) < n);
        }
    }
}
