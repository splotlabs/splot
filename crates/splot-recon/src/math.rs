// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 4.8 mathematical functions shared across reconstruction primitives.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::Result;
pub use splot_core::math::{
    clip3, round2, round2_i32, round2_signed, round2_signed_i32, round2_unsigned,
};

crate::pub_getters! {
    "AV2 `approx_divide(num, den)` via the shared §7.13.2.9 `resolve_divisor` implementation."
    fn approx_divide(num: u32, den: u32) -> Result<u16> => crate::intra_dc_math::approx_divide(num, den);
    "AV2 `resolve_division(N, D, shift)` used by CfL/MHCCP-style linear predictors."
    fn resolve_division(num: i32, den: i32, shift: u8) -> i16 => crate::intra_dc_math::resolve_division(num, den, shift);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approx_divide_is_total_for_large_denominators() -> Result<()> {
        let den = 1 << 23;
        assert_eq!(
            (
                approx_divide(1, den)?,
                approx_divide(den - 1, den)?,
                approx_divide(1, 1 << 24)?
            ),
            (0, 1, 0)
        );
        Ok(())
    }
}
