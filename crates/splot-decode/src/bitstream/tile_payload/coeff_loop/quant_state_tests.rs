// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const DC: CoeffScanEntry = CoeffScanEntry::new(0, 0, 0, 0);

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn acc(is_hidden: bool, sum_abs1: u32, use_tcq: bool) -> CoeffQuantStateAccumulator {
    let cfg = CoeffQuantStateConfig {
        is_hidden,
        sum_abs1,
        use_tcq,
        lossless: false,
    };
    CoeffQuantStateAccumulator::new(cfg)
}

#[test]
fn accumulator_applies_sign_and_updates_context_summary() {
    let mut s = acc(false, 0, false);
    let q = s.apply_entry(0, DC, true, 3).unwrap();
    let sum = NonZeroCoeffQuantState::from_accumulator(s);
    eqs! { (q, sum.cul_level(), sum.dc_category()) => (-3, 3, 1); }
}
#[test]
fn hidden_parity_and_tcq_adjust_quant() {
    #[rustfmt::skip]
    const TCQ: [[usize; 2]; 8] = [[0, 4], [4, 0], [1, 5], [5, 1], [6, 2], [2, 6], [7, 3], [3, 7]];
    eqs! { acc(true, 1, false).apply_entry(0, DC, false, 2).unwrap() => 5; acc(false, 0, true).apply_entry(0, DC, false, 1).unwrap() => 2; }
    for (s, row) in TCQ.iter().enumerate() {
        for (p, &next) in row.iter().enumerate() {
            ok! { next_tcq_state(s, p as u32) == next && ((next >> 1) & 1) == ((s >> 2) & 1); }
        }
    }
}
#[test]
fn hidden_parity_overflow_is_reported() {
    ok! { matches!(acc(true, 1, false).apply_entry(0, DC, false, u32::MAX).map_err(ResErr::into_kind), Err(E::QuantOverflow { operation: "2 * quant + sumAbs1", .. })); }
}
#[test]
fn strict_quant_magnitude_bounds_include_both_signs() {
    for (sign, exp) in [(false, (1 << 20) - 1), (true, -((1 << 20) - 1))] {
        eqs! { acc(false, 0, false).apply_entry(0, DC, sign, (1 << 20) - 1).unwrap() => exp; }
        ok! { matches!(acc(false, 0, false).apply_entry(0, DC, sign, 1 << 20).map_err(ResErr::into_kind), Err(E::QuantMagnitudeOutOfRange { index: 0, magnitude: 1_048_576 })); }
    }
}
#[test]
fn strict_quant_bound_is_checked_after_hidden_parity_and_tcq() {
    for mut s in [acc(true, 0, false), acc(false, 0, true)] {
        ok! { matches!(s.apply_entry(0, DC, false, 1 << 19).map_err(ResErr::into_kind), Err(E::QuantMagnitudeOutOfRange { magnitude: 1_048_576, .. })); }
    }
}
