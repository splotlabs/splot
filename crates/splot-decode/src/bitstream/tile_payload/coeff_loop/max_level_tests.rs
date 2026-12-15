// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use TransformClass as C;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }

fn entry(si: usize, r: usize, c: usize) -> CoeffScanEntry {
    CoeffScanEntry::new(si, r.saturating_mul(8).saturating_add(c), r, c)
}
fn cfg(plane: usize, tx_class: C, is_hidden: bool) -> CoeffMaxLevelConfig {
    CoeffMaxLevelConfig {
        plane,
        tx_class,
        is_hidden,
    }
}

#[test]
fn coefficient_max_level_derives_low_frequency_limits() {
    #[rustfmt::skip]
    const CS: [(usize, C, usize, usize, bool, u32); 12] = [
        (0, C::TwoD, 0, 3, true, 8), (0, C::TwoD, 2, 2, false, 6), (1, C::TwoD, 0, 0, true, 5),
        (1, C::TwoD, 0, 1, false, 6), (0, C::Horizontal, 7, 1, true, 8), (0, C::Horizontal, 0, 2, false, 6),
        (2, C::Horizontal, 7, 0, true, 5), (2, C::Horizontal, 0, 1, false, 6),
        (0, C::Vertical, 1, 7, true, 8), (0, C::Vertical, 2, 0, false, 6),
        (2, C::Vertical, 0, 7, true, 5), (2, C::Vertical, 1, 0, false, 6),
    ];
    for (p, tc, r, c, lf, ml) in CS {
        let e = entry(3, r, c);
        eqs! { coeff_is_low_frequency(e, p, tc) => lf; derive_coeff_max_level(e, cfg(p, tc, false)) => ml; }
    }
}
#[test]
fn coefficient_max_level_hidden_final_scan_entry_overrides_limit() {
    eqs! {
        derive_coeff_max_level(entry(0, 31, 31), cfg(0, C::TwoD, true)) => 3;
        derive_coeff_max_level(entry(1, 31, 31), cfg(0, C::TwoD, true)) => 6;
    }
}
#[test]
fn coefficient_max_level_pathological_coordinates_are_total() {
    let e = CoeffScanEntry::new(7, usize::MAX, usize::MAX, usize::MAX);
    assert!(!coeff_is_low_frequency(e, 0, C::TwoD));
    eqs! { derive_coeff_max_level(e, cfg(0, C::TwoD, false)) => 6; }
}
