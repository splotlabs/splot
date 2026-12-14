// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use proptest::prelude::*;

fn build_i32_row(n: usize, gaps: &[i32], rate_index: usize, count: i32) -> Vec<i32> {
    let mut row = vec![0i32; n + 1];
    let mut acc = 0i32;
    for (entry, &gap) in row.iter_mut().take(n - 1).zip(gaps) {
        acc += gap;
        *entry = acc;
    }
    row[n - 1] = rate_index as i32 | count << CDF_COUNT_SHIFT;
    row
}

fn is_expected_symbol_err(err: &Error) -> bool {
    matches!(
        err,
        Error::InvalidSymbolCdf { .. }
            | Error::InvalidSymbolDecoderState { .. }
            | Error::UnexpectedEof { .. }
    )
}

fn read_unary_bit_loop(decoder: &mut SymbolDecoder<'_>, max_bits: u32) -> u32 {
    let mut split = u64::from(decoder.range()) << max_bits;
    let mut scaled_value = decoder.scaled_bypass_value(max_bits);
    let (mut value, mut consumed) = (0, 0);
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
    value
}

fn arithmetic_state(d: &SymbolDecoder<'_>) -> (u64, i32, u64, u32, u64) {
    (
        d.dif,
        d.buffered,
        d.fed_bits,
        d.range_hi,
        d.frame_symbol_count,
    )
}

fn trusted_read<const L: usize>(
    d: &mut SymbolDecoder<'_>,
    row: &mut [u16; MAX_SYMBOLS + 1],
) -> u32 {
    row.first_chunk_mut::<L>()
        .map_or(u32::MAX, |prefix| d.read_trusted(prefix))
}

proptest! {
    #[test]
    fn symbol_decoder_and_hostile_cdfs_never_panic(
        data in proptest::collection::vec(any::<u8>(), 0..64),
        p in (0u32..40, 0i32..=32, MIN_SYMBOLS..=MAX_SYMBOLS, 0usize..PARA_ADJUSTMENT_LIST.len(), any::<i32>()),
        arb_row in proptest::collection::vec(any::<i32>(), 0..12),
        probs in proptest::collection::vec(any::<i32>(), MAX_SYMBOLS - 1),
        mut u16_row in proptest::array::uniform6(any::<u16>()),
    ) {
        let (literal_width, count, n, rate_index, hostile_count) = p;
        let mut d = SymbolDecoder::new(&data).unwrap();
        let _ = d.read_bool();
        let _ = d.read_literal(literal_width);
        let mut cdf = [8192, 16_384, 24_576, count << CDF_COUNT_SHIFT, 0];
        let _ = d.read_symbol(&mut cdf);
        let _ = d.finish();

        let mut d_arb = SymbolDecoder::new(&data).unwrap();
        let mut arb = arb_row;
        match d_arb.read_symbol(&mut arb) {
            Ok(sym) => prop_assert!(usize::from(sym.get()) < arb.len().saturating_sub(1)),
            Err(err) => prop_assert!(is_expected_symbol_err(&err), "unexpected error: {err:?}"),
        }

        if data.len() >= 2 {
            let mut d_hostile_u16 = SymbolDecoder::new(&data).unwrap();
            for _ in 0..8 {
                prop_assert!(d_hostile_u16.read_trusted(&mut u16_row) < 5);
            }
            let mut row = vec![0i32; n + 1];
            row[..n - 1].copy_from_slice(&probs[..n - 1]);
            row[n - 1] = rate_index as i32 | hostile_count << CDF_COUNT_SHIFT;
            let cfg = SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
            let mut d_trusted = SymbolDecoder::with_config(&data, cfg).unwrap();
            match d_trusted.read_symbol(&mut row) {
                Ok(sym) => prop_assert!(usize::from(sym.get()) < n),
                Err(err) => prop_assert!(is_expected_symbol_err(&err), "unexpected error: {err:?}"),
            }
        }
    }

    #[test]
    fn valid_cdf_invariants_trusted_and_compact_match(
        n in MIN_SYMBOLS..=MAX_SYMBOLS,
        gaps in proptest::collection::vec(1i32..=4000, MAX_SYMBOLS - 1),
        mut sorted_probs in proptest::collection::vec(0i32..=CDF_PROB_SCALE as i32, MAX_SYMBOLS - 1),
        p in (0usize..PARA_ADJUSTMENT_LIST.len(), 0i32..=MAX_CDF_COUNT, any::<bool>()),
        data in proptest::collection::vec(any::<u8>(), 2..16),
    ) {
        let (rate_index, count, update_enabled) = p;
        let row = build_i32_row(n, &gaps, rate_index, count);
        let mode = if update_enabled { CdfUpdateMode::Enabled } else { CdfUpdateMode::Disabled };
        let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
        let (mut r1, mut r2) = (row.clone(), row.clone());
        let s1 = SymbolDecoder::with_config(&data, cfg).unwrap().read_symbol(&mut r1).unwrap();
        let s2 = SymbolDecoder::with_config(&data, cfg).unwrap().read_symbol(&mut r2).unwrap();
        prop_assert!((s1.get() as usize) < n && s1 == s2 && r1 == r2);
        if update_enabled {
            for &v in r1.iter().take(n - 1) {
                prop_assert!((1..=CDF_PROB_MAX).contains(&v));
            }
            prop_assert!(r1[n - 1] >> CDF_COUNT_SHIFT <= MAX_CDF_COUNT);
        } else {
            prop_assert_eq!(&r1, &row);
        }

        let trusted_cfg = SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
        let (mut d_val, mut d_trusted) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::with_config(&data, trusted_cfg).unwrap());
        let (mut v_row, mut t_row) = (row.clone(), row);
        prop_assert_eq!(d_val.read_symbol(&mut v_row).unwrap(), d_trusted.read_symbol(&mut t_row).unwrap());
        prop_assert_eq!(v_row, t_row);
        prop_assert_eq!(d_val.checkpoint(), d_trusted.checkpoint());

        sorted_probs[..n - 1].sort_unstable();
        let mut wide_row = vec![0i32; n + 1];
        wide_row[..n - 1].copy_from_slice(&sorted_probs[..n - 1]);
        wide_row[n - 1] = rate_index as i32 | count << CDF_COUNT_SHIFT;
        let mut compact: Vec<u16> = wide_row.iter().map(|&v| v as u16).collect();
        let ws = SymbolDecoder::with_config(&data, trusted_cfg).unwrap().read_symbol(&mut wide_row);
        let ns = SymbolDecoder::with_config(&data, trusted_cfg).unwrap().read_symbol_u16(&mut compact);
        prop_assert_eq!(ws.is_ok(), ns.is_ok());
        if let (Ok(ws), Ok(ns)) = (ws, ns) {
            prop_assert_eq!(ws, ns);
            prop_assert_eq!(compact.into_iter().map(i32::from).collect::<Vec<_>>(), wide_row);
        }
    }

    #[test]
    fn read_trusted_matches_checked_reads(
        n in MIN_SYMBOLS..=MAX_SYMBOLS,
        gaps in proptest::collection::vec(1u16..=4000, MAX_SYMBOLS - 1),
        p in (0u16..PARA_ADJUSTMENT_LIST.len() as u16, 0u16..=MAX_CDF_COUNT as u16, any::<bool>(), any::<bool>()),
        data in proptest::collection::vec(any::<u8>(), 2..24),
    ) {
        let (rate_index, count, update, validated) = p;
        let mut row = [0u16; MAX_SYMBOLS + 1];
        let mut acc = 0u16;
        for (entry, &gap) in row.iter_mut().take(n - 1).zip(&gaps) {
            acc += gap;
            *entry = acc;
        }
        row[n - 1] = rate_index | count << CDF_COUNT_SHIFT;
        let mode = if update { CdfUpdateMode::Enabled } else { CdfUpdateMode::Disabled };
        let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
        let row_cfg = cfg.with_cdf_validation_mode(CdfValidationMode::Trusted);
        let mut checked = SymbolDecoder::with_config(&data, cfg).unwrap();
        let mut trusted = SymbolDecoder::with_config(&data, if validated { cfg } else { row_cfg }).unwrap();
        let mut row_reader = SymbolDecoder::with_config(&data, row_cfg).unwrap();
        let (mut c_row, mut t_row, mut s_row) = (row, row, row);
        prop_assert_eq!(checked.read_trusted_row(&mut s_row[..=n]), None);
        for _ in 0..12 {
            let expected = checked.read_symbol_u16(&mut c_row[..=n]).unwrap();
            let got = match n {
                2 => trusted_read::<3>(&mut trusted, &mut t_row),
                3 => trusted_read::<4>(&mut trusted, &mut t_row),
                4 => trusted_read::<5>(&mut trusted, &mut t_row),
                5 => trusted_read::<6>(&mut trusted, &mut t_row),
                6 => trusted_read::<7>(&mut trusted, &mut t_row),
                7 => trusted_read::<8>(&mut trusted, &mut t_row),
                _ => trusted_read::<9>(&mut trusted, &mut t_row),
            };
            prop_assert_eq!((u32::from(expected.get()), c_row, checked.checkpoint()), (got, t_row, trusted.checkpoint()));
            prop_assert_eq!(row_reader.read_trusted_row(&mut s_row[..=n]), Some(got));
            prop_assert_eq!((s_row, row_reader.checkpoint()), (t_row, trusted.checkpoint()));
        }
    }

    #[test]
    fn bypass_bool_run_and_scaled_bypass_match_reference(
        data in proptest::collection::vec(any::<u8>(), 2..40),
        p in (0usize..8, 0u32..=32, 0u32..=MAX_LITERAL_BITS),
        runs in proptest::collection::vec(0usize..70, 1..5),
    ) {
        let (skew, advance, bits) = p;
        let (mut checked, mut trusted) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap());
        let mut row = [16384u16, 0, 0];
        for step in 0..40 {
            if step % 8 == skew {
                checked.read_symbol_u16(&mut row.clone()).unwrap();
                trusted.read_symbol_u16(&mut row).unwrap();
            }
            prop_assert_eq!(checked.read_literal(1).unwrap() != 0, trusted.read_bool_trusted());
            prop_assert_eq!(checked.checkpoint(), trusted.checkpoint());
        }

        let (mut c2, mut bulk) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap());
        let (mut cr, mut br) = ([12000u16, 0, 0], [12000u16, 0, 0]);
        for len in runs {
            c2.read_symbol_u16(&mut cr).unwrap();
            bulk.read_symbol_u16(&mut br).unwrap();
            let mut run = bulk.bypass_run();
            for _ in 0..len {
                prop_assert_eq!(c2.read_literal(1).unwrap() != 0, bulk.read_bool_in(&mut run));
            }
            bulk.end_bypass_run(run);
            prop_assert_eq!(c2.checkpoint(), bulk.checkpoint());
        }

        let mut d = SymbolDecoder::new(&data).unwrap();
        let _ = d.read_literal(advance);
        let cp = d.checkpoint();
        let num_bits = d.symbol_max_bits().clamp(0, i64::from(bits)) as u32;
        let value = (0..num_bits).fold(0u64, |acc, off| {
            (acc << 1) | u64::from(d.bit_at(cp.consumed_bits.get() + u64::from(off)).unwrap_or(0))
        });
        let reference = (u64::from(cp.symbol_value) << bits) | ((value << (bits - num_bits)) ^ mask_for_bits(bits));
        prop_assert_eq!(d.scaled_bypass_value(bits), reference);
        prop_assert_eq!(d.checkpoint(), cp);
    }

    #[test]
    fn read_unary_matches_bit_loop_on_arbitrary_payloads(
        data in proptest::collection::vec(any::<u8>(), 0..24),
        lead in proptest::collection::vec(0u32..=32, 0..4),
        widths in proptest::collection::vec(0u32..=MAX_LITERAL_BITS, 1..12),
    ) {
        let (mut fast, mut oracle) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap());
        for d in [&mut fast, &mut oracle] {
            let mut row = [8192u16, 16_384, 24_576, 0, 0];
            for &bits in &lead {
                d.read_symbol_u16(&mut row).unwrap();
                d.read_literal(bits).unwrap();
            }
        }
        for max_bits in widths {
            let expected = read_unary_bit_loop(&mut oracle, max_bits);
            prop_assert_eq!(fast.read_unary(max_bits).unwrap(), expected);
            prop_assert_eq!(arithmetic_state(&fast), arithmetic_state(&oracle));
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn word_and_lane_read_n(
    n: usize,
    token: LaneToken,
    (w, wr): (&mut SymbolDecoder<'_>, &mut [u16]),
    (l, lr): (&mut SymbolDecoder<'_>, &mut [u16]),
    update: bool,
) -> (u32, u32) {
    match n {
        3 => (
            w.read_selected::<3>(wr, update, ReadPath::Word),
            l.read_selected::<3>(lr, update, ReadPath::Lanes(token)),
        ),
        4 => (
            w.read_selected::<4>(wr, update, ReadPath::Word),
            l.read_selected::<4>(lr, update, ReadPath::Lanes(token)),
        ),
        5 => (
            w.read_selected::<5>(wr, update, ReadPath::Word),
            l.read_selected::<5>(lr, update, ReadPath::Lanes(token)),
        ),
        _ => (
            w.read_selected::<6>(wr, update, ReadPath::Word),
            l.read_selected::<6>(lr, update, ReadPath::Lanes(token)),
        ),
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
proptest! {
    #[test]
    fn trusted_word_and_lane_paths_match_and_survive_hostile(
        n in 3usize..=6,
        gaps in proptest::collection::vec(prop_oneof![Just(0u32), 1u32..=20_000], MAX_SYMBOLS - 1),
        hostile in proptest::array::uniform9(any::<u16>()),
        p in (0u16..PARA_ADJUSTMENT_LIST.len() as u16, 0u16..=MAX_CDF_COUNT as u16, any::<bool>()),
        data in proptest::collection::vec(any::<u8>(), 2..24),
    ) {
        let Some(token) = lane_token() else { return Ok(()); };
        let (rate_index, count, update) = p;
        let mut row = [0u16; MAX_SYMBOLS + 1];
        let mut acc = 0u32;
        for (entry, &gap) in row.iter_mut().take(n - 1).zip(&gaps) {
            acc = (acc + gap).min(CDF_PROB_SCALE);
            *entry = acc as u16;
        }
        row[n - 1] = rate_index | count << CDF_COUNT_SHIFT;
        let (mut wr, mut lr) = (row, row);
        let (mut w, mut l) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap());
        for _ in 0..12 {
            let (fw, fl) = word_and_lane_read_n(n, token, (&mut w, &mut wr[..=n]), (&mut l, &mut lr[..=n]), update);
            prop_assert_eq!((fw, wr, w.checkpoint()), (fl, lr, l.checkpoint()));
        }
        let (mut hwr, mut hlr) = (hostile, hostile);
        let (mut hw, mut hl) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap());
        for _ in 0..8 {
            let (fw, fl) = word_and_lane_read_n(n, token, (&mut hw, &mut hwr[..=n]), (&mut hl, &mut hlr[..=n]), update);
            prop_assert!((fw as usize) < n && (fl as usize) < n);
        }
    }
}
