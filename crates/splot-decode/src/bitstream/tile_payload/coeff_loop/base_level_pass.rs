// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Configuration, errors and parity summary of the ordinary non-FSC base/level pass.

use splot_recon::TransformClass;

use super::quant_state::next_tcq_state;
use super::{COEFF_BASE_RANGE, CoeffBaseSymbolReadError, NUM_BASE_LEVELS};

const PHTHRESH: usize = 4;
const SUMMARY_TCQ_MASK: u32 = 0b111;
const SUMMARY_PARITY_SHIFT: u32 = 3;
const SUMMARY_COUNT_SHIFT: u32 = 4;
const SUMMARY_COUNT_MASK: u32 = 0b1111;

pub_structs! {
    /// Packed cross-coefficient TCQ and parity-hiding state.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct CoeffBaseFirstPassSummary { packed: u32 }
}

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum CoeffBaseDerivedLevelPassError {
        #[error("coefficient quant length {quant_len} exceeds the block's {coeff_count} coefficients")]
        QuantLenExceedsBlock { quant_len: usize, coeff_count: usize },
        #[error("coefficient base/level config cannot enable parity hiding and TCQ together")]
        InconsistentParityAndTcq,
        #[error("coefficient base/level config enables parity hiding or TCQ outside their planes and classes")]
        UnsupportedToolClass,
        #[error("coefficient base/level base symbol read failed: {0}")]
        Base(#[from] CoeffBaseSymbolReadError),
    }
}

impl CoeffBaseFirstPassSummary {
    pub_getters! {
        "Sum-abs1 parity bit." #[must_use] const fn sum_abs1(self) -> u32 => (self.packed >> SUMMARY_PARITY_SHIFT) & 1;
        "Whether DC parity hiding is active." #[must_use] const fn is_hidden(self) -> bool => ((self.packed >> SUMMARY_COUNT_SHIFT) & SUMMARY_COUNT_MASK) >= PHTHRESH as u32;
    }

    const fn tcq_state(self) -> usize {
        (self.packed & SUMMARY_TCQ_MASK) as usize
    }

    #[expect(clippy::inline_always, reason = "measured: per-coefficient update")]
    #[inline(always)]
    pub fn update_after_level<const TCQ: bool, const PH: bool>(
        &mut self,
        scan_index: usize,
        level: u32,
    ) {
        if TCQ {
            let tcq = next_tcq_state(self.tcq_state(), level);
            self.packed = (self.packed & !SUMMARY_TCQ_MASK) | tcq as u32;
        }
        if PH && level != 0 && scan_index > 0 {
            let clipped = level.min(NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1);
            let parity = ((self.packed >> SUMMARY_PARITY_SHIFT) & 1) ^ (clipped & 1);
            let count = ((self.packed >> SUMMARY_COUNT_SHIFT) & SUMMARY_COUNT_MASK)
                .min(SUMMARY_COUNT_MASK - 1);
            self.packed = (self.packed
                & !(SUMMARY_COUNT_MASK << SUMMARY_COUNT_SHIFT)
                & !(1 << SUMMARY_PARITY_SHIFT))
                | (parity << SUMMARY_PARITY_SHIFT)
                | ((count + 1) << SUMMARY_COUNT_SHIFT);
        }
    }
}

/// The `tx_class` index of the context tables (2D, horizontal, vertical).
#[inline]
pub const fn tx_class_index(tx_class: TransformClass) -> usize {
    match tx_class {
        TransformClass::TwoD => 0,
        TransformClass::Horizontal => 1,
        TransformClass::Vertical => 2,
    }
}
