// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use proptest::prelude::*;
fn build_i32_row(n: usize, gaps: &[i32], rate_index: usize, count: i32) -> Vec<i32> {
    let (mut row, mut acc) = (vec![0i32; n + 1], 0i32);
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
fn read_unary_bit_loop(d: &mut SymbolDecoder<'_>, max_bits: u32) -> u32 {
    let (mut split, mut scaled) = (
        u64::from(d.range()) << max_bits,
        d.scaled_bypass_value(max_bits),
    );
    let (mut value, mut consumed) = (0, 0);
    for _ in 0..max_bits {
        split >>= 1;
        consumed += 1;
        if scaled < split {
            break;
        }
        scaled -= split;
        value += 1;
    }
    d.advance_bypass(
        consumed,
        u32::try_from(scaled >> (max_bits - consumed)).unwrap(),
    );
    d.count_symbols(u64::from(consumed));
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
        .map_or(u32::MAX, |p| d.read_trusted(p))
}
proptest! {
    #[test]
    fn symbol_decoder_and_hostile_cdfs_never_panic(
        data in proptest::collection::vec(any::<u8>(), 0..64),
        p in (0u32..40, 0i32..=32, MIN_SYMBOLS..=MAX_SYMBOLS, 0usize..PARA_ADJUSTMENT_LIST.len(), any::<i32>()),
        mut arb in proptest::collection::vec(any::<i32>(), 0..12),
        probs in proptest::collection::vec(any::<i32>(), MAX_SYMBOLS - 1),
        mut u16_row in proptest::array::uniform6(any::<u16>()),
    ) {
        let (lit_w, count, n, rate_index, hostile_count) = p;
        let mut d = SymbolDecoder::new(&data).unwrap();
        let mut cdf = [8192, 16_384, 24_576, count << CDF_COUNT_SHIFT, 0];
        let _ = (d.read_bool(), d.read_literal(lit_w), d.read_symbol(&mut cdf), d.finish());
        match SymbolDecoder::new(&data).unwrap().read_symbol(&mut arb) {
            Ok(sym) => prop_assert!(usize::from(sym.get()) < arb.len().saturating_sub(1)),
            Err(err) => prop_assert!(is_expected_symbol_err(&err), "unexpected error: {err:?}"),
        }
        if data.len() >= 2 {
            let mut dh = SymbolDecoder::new(&data).unwrap();
            for _ in 0..8 { prop_assert!(dh.read_trusted(&mut u16_row) < 5); }
            let mut row = vec![0i32; n + 1];
            row[..n - 1].copy_from_slice(&probs[..n - 1]);
            row[n - 1] = rate_index as i32 | hostile_count << CDF_COUNT_SHIFT;
            let cfg = SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
            match SymbolDecoder::with_config(&data, cfg).unwrap().read_symbol(&mut row) {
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
        let (rate_index, count, upd) = p;
        let row = build_i32_row(n, &gaps, rate_index, count);
        let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(if upd { CdfUpdateMode::Enabled } else { CdfUpdateMode::Disabled });
        let (mut r1, mut r2) = (row.clone(), row.clone());
        let (s1, s2) = (
            SymbolDecoder::with_config(&data, cfg).unwrap().read_symbol(&mut r1).unwrap(),
            SymbolDecoder::with_config(&data, cfg).unwrap().read_symbol(&mut r2).unwrap(),
        );
        prop_assert!((s1.get() as usize) < n && s1 == s2 && r1 == r2);
        if upd {
            prop_assert!(r1.iter().take(n - 1).all(|&v| (1..=CDF_PROB_MAX).contains(&v)));
            prop_assert!(r1[n - 1] >> CDF_COUNT_SHIFT <= MAX_CDF_COUNT);
        } else {
            prop_assert_eq!(&r1, &row);
        }
        let tcfg = SymbolDecoderConfig::new().with_cdf_validation_mode(CdfValidationMode::Trusted);
        let (mut dv, mut dt) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::with_config(&data, tcfg).unwrap());
        let (mut vr, mut tr) = (row.clone(), row);
        prop_assert_eq!(dv.read_symbol(&mut vr).unwrap(), dt.read_symbol(&mut tr).unwrap());
        prop_assert_eq!((vr, dv.checkpoint()), (tr, dt.checkpoint()));
        sorted_probs[..n - 1].sort_unstable();
        let mut wide = vec![0i32; n + 1];
        wide[..n - 1].copy_from_slice(&sorted_probs[..n - 1]);
        wide[n - 1] = rate_index as i32 | count << CDF_COUNT_SHIFT;
        let mut compact: Vec<u16> = wide.iter().map(|&v| v as u16).collect();
        let ws = SymbolDecoder::with_config(&data, tcfg).unwrap().read_symbol(&mut wide);
        let ns = SymbolDecoder::with_config(&data, tcfg).unwrap().read_symbol_u16(&mut compact);
        prop_assert_eq!(ws.is_ok(), ns.is_ok());
        if let (Ok(ws), Ok(ns)) = (ws, ns) {
            prop_assert_eq!((ws, compact.into_iter().map(i32::from).collect::<Vec<_>>()), (ns, wide));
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
        let (mut row, mut acc) = ([0u16; MAX_SYMBOLS + 1], 0u16);
        for (e, &g) in row.iter_mut().take(n - 1).zip(&gaps) { acc += g; *e = acc; }
        row[n - 1] = rate_index | count << CDF_COUNT_SHIFT;
        let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(if update { CdfUpdateMode::Enabled } else { CdfUpdateMode::Disabled });
        let rcfg = cfg.with_cdf_validation_mode(CdfValidationMode::Trusted);
        let (mut chk, mut trd, mut rr) = (
            SymbolDecoder::with_config(&data, cfg).unwrap(),
            SymbolDecoder::with_config(&data, if validated { cfg } else { rcfg }).unwrap(),
            SymbolDecoder::with_config(&data, rcfg).unwrap(),
        );
        let (mut cr, mut tr, mut sr) = (row, row, row);
        let (mut carried, mut cached, mut prev) = (trd.clone(), row, None);
        prop_assert_eq!(chk.read_trusted_row(&mut sr[..=n]), None);
        for _ in 0..12 {
            let exp = chk.read_symbol_u16(&mut cr[..=n]).unwrap();
            let got = match n {
                2 => trusted_read::<3>(&mut trd, &mut tr), 3 => trusted_read::<4>(&mut trd, &mut tr),
                4 => trusted_read::<5>(&mut trd, &mut tr), 5 => trusted_read::<6>(&mut trd, &mut tr),
                6 => trusted_read::<7>(&mut trd, &mut tr), 7 => trusted_read::<8>(&mut trd, &mut tr),
                _ => trusted_read::<9>(&mut trd, &mut tr),
            };
            prop_assert_eq!((u32::from(exp.get()), cr, chk.checkpoint()), (got, tr, trd.checkpoint()));
            prop_assert_eq!((rr.read_trusted_row(&mut sr[..=n]), sr, rr.checkpoint()), (Some(got), tr, trd.checkpoint()));
            if n == 4 {
                let (symbol, word) = carried.read_trusted_carried(cached.first_chunk_mut::<5>().unwrap(), prev);
                prop_assert_eq!((symbol, cached, carried.checkpoint()), (got, cr, chk.checkpoint()));
                prop_assert!(cr[..4].iter().flat_map(|v| v.to_le_bytes()).eq(word.to_le_bytes()));
                prev = Some(word);
            }
        }
    }
    #[test]
    fn bypass_bool_run_and_scaled_bypass_match_reference(
        data in proptest::collection::vec(any::<u8>(), 2..40),
        p in (0usize..8, 0u32..=32, 0u32..=MAX_LITERAL_BITS),
        runs in proptest::collection::vec(0usize..70, 1..5),
    ) {
        let (skew, advance, bits) = p;
        let (mut chk, mut trd, mut row) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap(), [16384u16, 0, 0]);
        for step in 0..40 {
            if step % 8 == skew { chk.read_symbol_u16(&mut row.clone()).unwrap(); trd.read_symbol_u16(&mut row).unwrap(); }
            prop_assert_eq!((chk.read_literal(1).unwrap() != 0, chk.checkpoint()), (trd.read_bool_trusted(), trd.checkpoint()));
        }
        let (mut c2, mut bulk, mut cr, mut br) = (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap(), [12000u16, 0, 0], [12000u16, 0, 0]);
        for len in runs {
            c2.read_symbol_u16(&mut cr).unwrap();
            bulk.read_symbol_u16(&mut br).unwrap();
            let mut run = bulk.bypass_run();
            for _ in 0..len { prop_assert_eq!(c2.read_literal(1).unwrap() != 0, bulk.read_bool_in(&mut run)); }
            bulk.end_bypass_run(run);
            prop_assert_eq!(c2.checkpoint(), bulk.checkpoint());
        }
        let mut d = SymbolDecoder::new(&data).unwrap();
        let _ = d.read_literal(advance);
        let cp = d.checkpoint();
        let nb = d.symbol_max_bits().clamp(0, i64::from(bits)) as u32;
        let val = (0..nb).fold(0u64, |acc, off| (acc << 1) | u64::from(d.bit_at(cp.consumed_bits.get() + u64::from(off)).unwrap_or(0)));
        prop_assert_eq!((d.scaled_bypass_value(bits), d.checkpoint()), ((u64::from(cp.symbol_value) << bits) | ((val << (bits - nb)) ^ mask_for_bits(bits)), cp));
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
            for &b in &lead { d.read_symbol_u16(&mut row).unwrap(); d.read_literal(b).unwrap(); }
        }
        for max_bits in widths {
            let exp = read_unary_bit_loop(&mut oracle, max_bits);
            prop_assert_eq!((fast.read_unary(max_bits).unwrap(), arithmetic_state(&fast)), (exp, arithmetic_state(&oracle)));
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
    macro_rules! pair {
        ($k:literal) => {
            (
                w.read_selected::<$k>(wr, update, ReadPath::Word),
                l.read_selected::<$k>(lr, update, ReadPath::Lanes(token)),
            )
        };
    }
    match n {
        3 => pair!(3),
        4 => pair!(4),
        5 => pair!(5),
        _ => pair!(6),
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
        let ((rate_index, count, update), mut row, mut acc) = (p, [0u16; MAX_SYMBOLS + 1], 0u32);
        for (e, &g) in row.iter_mut().take(n - 1).zip(&gaps) { acc = (acc + g).min(CDF_PROB_SCALE); *e = acc as u16; }
        row[n - 1] = rate_index | count << CDF_COUNT_SHIFT;
        let ((mut wr, mut lr), (mut w, mut l)) = ((row, row), (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap()));
        for _ in 0..12 {
            let (fw, fl) = word_and_lane_read_n(n, token, (&mut w, &mut wr[..=n]), (&mut l, &mut lr[..=n]), update);
            prop_assert_eq!((fw, wr, w.checkpoint()), (fl, lr, l.checkpoint()));
        }
        let ((mut hwr, mut hlr), (mut hw, mut hl)) = ((hostile, hostile), (SymbolDecoder::new(&data).unwrap(), SymbolDecoder::new(&data).unwrap()));
        for _ in 0..8 {
            let (fw, fl) = word_and_lane_read_n(n, token, (&mut hw, &mut hwr[..=n]), (&mut hl, &mut hlr[..=n]), update);
            prop_assert!((fw as usize) < n && (fl as usize) < n);
        }
    }
}
