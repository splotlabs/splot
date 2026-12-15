// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_core::error::{Error, SymbolDecoderErrorKind};
use splot_core::symbol::{
    CDF_COUNT_SHIFT, CdfUpdateMode, CdfValidationMode, SymbolDecoder, SymbolDecoderConfig,
};
use splot_fuzz::{FuzzInput, malformed_cdf_row};

fuzz_target!(|data: &[u8]| {
    let &[flags, plen_seed, ref rest @ ..] = data else {
        return;
    };
    let (payload, rest) = rest.split_at(usize::from(plen_seed).min(128).min(rest.len()));
    let &[op_seed, ref ops @ ..] = rest else {
        return;
    };
    let mode = [CdfUpdateMode::Disabled, CdfUpdateMode::Enabled][usize::from(flags & 1)];
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
    let (Ok(mut dec), Ok(mut trusted)) = (
        SymbolDecoder::with_config(payload, cfg),
        SymbolDecoder::with_config(
            payload,
            cfg.with_cdf_validation_mode(CdfValidationMode::Trusted),
        ),
    ) else {
        return;
    };
    let (mut input, mut prev_cp) = (FuzzInput::new(ops), dec.checkpoint());
    for _ in 0..1 + usize::from(op_seed % 32) {
        match input.byte() % 7 {
            0 => {
                let _ = dec.read_bool();
            }
            1 => {
                let (w, before) = (u32::from(input.byte() % 41), dec.symbol_count());
                match dec.read_literal(w) {
                    Ok(v) => assert!(w <= 32 && (w == 32 || v < (1u32 << w))),
                    Err(Error::InvalidSymbolDecoderState {
                        kind: SymbolDecoderErrorKind::LiteralWidthTooLarge { requested, max },
                        ..
                    }) => assert!(requested > max && dec.symbol_count() == before),
                    Err(_) => {}
                }
            }
            2 => {
                let n = 2 + usize::from(input.byte() % 7);
                let mut cdf: Vec<i32> = (0..n - 1)
                    .map(|i| (((i + 1) * 32_768 / n) as i32).clamp(1, 32_767))
                    .collect();
                cdf.extend([
                    i32::from(input.byte() % 125) | i32::from(input.byte() % 33) << CDF_COUNT_SHIFT,
                    0,
                ]);
                let before = cdf.clone();
                if let Ok(sym) = dec.read_symbol(&mut cdf) {
                    assert!(
                        usize::from(sym.get()) < n
                            && cdf.len() == before.len()
                            && (mode != CdfUpdateMode::Disabled || cdf == before)
                    );
                    let m = cdf.len() - 1;
                    assert!(
                        (0..m - 1)
                            .all(|i| (1..=32_767).contains(&cdf[i])
                                && (i == 0 || cdf[i] > cdf[i - 1]))
                    );
                    assert!(
                        (0..125).contains(&(cdf[m - 1] & 127))
                            && (0..=32).contains(&(cdf[m - 1] >> CDF_COUNT_SHIFT))
                            && cdf[m] == 0
                    );
                }
            }
            3 => {
                let mut cdf = malformed_cdf_row(&mut input, 125);
                let before = cdf.clone();
                if dec.read_symbol(&mut cdf).is_err() {
                    assert_eq!(cdf, before);
                }
            }
            4 => {
                let cp = dec.checkpoint();
                assert!(
                    cp.consumed_bits >= prev_cp.consumed_bits
                        && cp.symbol_count >= prev_cp.symbol_count
                );
                prev_cp = cp;
            }
            5 => {
                let count = dec.symbol_count();
                let res = if flags & 2 == 0 {
                    dec.exit_symbol()
                } else {
                    dec.finish()
                };
                if let Ok(s) = res {
                    let bits = (payload.len() as u64).saturating_mul(8);
                    assert!(
                        s.symbol_count == count
                            && s.consumed_bits.get() <= bits
                            && s.trailing_bit_position.get() < bits
                    );
                    assert!(
                        s.padding_end_position.get() <= bits
                            && s.padding_end_position.get() % 8 == 0
                    );
                    assert!(
                        s.trailing_bit_position <= s.padding_end_position
                            && s.consumed_bits == s.padding_end_position
                    );
                }
                return;
            }
            _ => {
                let len = 3 + usize::from(input.byte() % 7);
                let mut cdf: Vec<u16> = (0..len).map(|_| input.word()).collect();
                if let Some(sym) = trusted.read_trusted_row(&mut cdf) {
                    assert!((sym as usize) < len - 1);
                }
            }
        }
    }
});
