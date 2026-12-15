// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Ordinary non-FSC coefficient quantized-state writes.

use super::CoeffScanEntry;

const TCQ_STATES: usize = 8;
pub const MAX_CONFORMING_QUANT_MAGNITUDE: u32 = 1 << 20;

/// `Tcq_Next_State[ tcqState ][ parity & 1 ]` (§ 5.20.7.27).
#[inline]
pub const fn next_tcq_state(tcq_state: usize, parity: u32) -> usize {
    let state = tcq_state & (TCQ_STATES - 1);
    (state >> 1) | ((((state >> 2) ^ state ^ parity as usize) & 1) << 2)
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffQuantStateConfig { pub is_hidden: bool, pub sum_abs1: u32, pub use_tcq: bool, pub lossless: bool }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct NonZeroCoeffQuantState { cul_level: u8, dc_category: u8 }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffQuantStateAccumulator {
        is_hidden: bool, sum_abs1: u32, use_tcq: bool, lossless: bool,
        cul_level: u8, dc_category: u8, tcq_state: usize,
    }
}

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum CoeffQuantStateWriteError {
        #[error("coefficient quant input {index} overflowed during {operation}")]
        QuantOverflow { index: usize, operation: &'static str },
        #[error("coefficient quant input {index} has nonconforming magnitude {magnitude}; expected less than 1 << 20")]
        QuantMagnitudeOutOfRange { index: usize, magnitude: u32 },
    }
}

impl NonZeroCoeffQuantState {
    pub(crate) const fn from_accumulator(s: CoeffQuantStateAccumulator) -> Self {
        Self {
            cul_level: s.cul_level,
            dc_category: s.dc_category,
        }
    }
    #[must_use]
    pub(crate) const fn cul_level(&self) -> u8 {
        self.cul_level
    }
    #[must_use]
    pub(crate) const fn dc_category(&self) -> u8 {
        self.dc_category
    }
}

impl CoeffQuantStateAccumulator {
    pub const fn new(c: CoeffQuantStateConfig) -> Self {
        Self {
            is_hidden: c.is_hidden,
            sum_abs1: c.sum_abs1,
            use_tcq: c.use_tcq,
            lossless: c.lossless,
            cul_level: 0,
            dc_category: 0,
            tcq_state: 0,
        }
    }

    #[must_use]
    pub(crate) fn with_cul_level(self, level_sum: u32) -> Self {
        Self {
            cul_level: level_sum.min(4) as u8,
            ..self
        }
    }

    #[inline]
    pub(crate) fn set_dc_sign(&mut self, sign: bool) {
        self.dc_category = if sign { 1 } else { 2 };
    }

    #[inline]
    pub(crate) fn set_tcq_q0(&mut self, q0: bool) {
        self.tcq_state = usize::from(q0) << 1;
    }

    #[inline]
    pub(crate) fn add_level(&mut self, quant: u32) {
        self.cul_level = 4.min(u32::from(self.cul_level).saturating_add(quant)) as u8;
    }

    /// Return the checked reconstruction magnitude.
    #[expect(clippy::inline_always, reason = "measured: per-coefficient quant step")]
    #[inline(always)]
    pub fn quant_magnitude(
        &self,
        index: usize,
        mut quant: u32,
        tcq_q0: bool,
    ) -> Result<u32, CoeffQuantStateWriteError> {
        if !self.lossless && self.use_tcq && quant > 0 {
            quant = quant
                .checked_mul(2)
                .and_then(|v| v.checked_sub(u32::from(tcq_q0)))
                .ok_or(CoeffQuantStateWriteError::QuantOverflow {
                    index,
                    operation: "quant * 2 - q0",
                })?;
        }
        if quant >= MAX_CONFORMING_QUANT_MAGNITUDE {
            return Err(CoeffQuantStateWriteError::QuantMagnitudeOutOfRange {
                index,
                magnitude: quant,
            });
        }
        Ok(quant)
    }

    #[inline]
    pub fn apply_entry(
        &mut self,
        index: usize,
        entry: CoeffScanEntry,
        sign: bool,
        mut quant: u32,
    ) -> Result<i32, CoeffQuantStateWriteError> {
        if self.is_hidden && entry.scan_index() == 0 {
            quant = quant
                .checked_mul(2)
                .and_then(|v| v.checked_add(self.sum_abs1))
                .ok_or(CoeffQuantStateWriteError::QuantOverflow {
                    index,
                    operation: "2 * quant + sumAbs1",
                })?;
        }
        if entry.pos() == 0 && quant > 0 {
            self.set_dc_sign(sign);
        }
        self.add_level(quant);
        let q0 = (self.tcq_state >> 1) & 1 != 0;
        if !self.lossless && self.use_tcq {
            self.tcq_state = next_tcq_state(self.tcq_state, quant);
        }
        let mag = self.quant_magnitude(index, quant, q0)? as i32;
        Ok(if sign { -mag } else { mag })
    }
}

#[cfg(test)]
#[path = "quant_state_tests.rs"]
mod tests;
