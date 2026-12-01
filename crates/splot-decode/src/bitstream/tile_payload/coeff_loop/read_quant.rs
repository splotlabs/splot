// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Ordinary non-FSC coefficient `read_quant` syntax.
//!
//! Feature tracking: `DECODE-COEFF-READ-QUANT-SYNTAX`.

use splot_core::Error as CoreError;
use splot_core::symbol::SymbolDecoder;

use super::quant_state::CoeffQuantReadInput;
use super::scan_walk::CoeffScanEntry;

const MIN_M: u32 = 1;
const MAX_M: u32 = 6;
const MAX_COEFF_REM_BITS: u32 = 32;
pub(crate) const MAX_EXP_GOLOMB_PREFIX_BITS: u32 = 21;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CoeffReadQuantConfig {
    pub(crate) is_hidden: bool,
    pub(crate) allow_tcq: bool,
    pub(crate) hr_level_avg: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CoeffReadQuantInput {
    pub(crate) entry: CoeffScanEntry,
    pub(crate) level: u32,
    pub(crate) max_level: u32,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CoeffReadQuantError {
    #[error("coefficient read_quant input {index} has invalid maxLevel {max_level}")]
    InvalidMaxLevel {
        index: usize,
        max_level: u32,
        allow_tcq: bool,
    },
    #[error("coefficient read_quant input {index} literal read failed for {syntax}: {source}")]
    LiteralRead {
        index: usize,
        syntax: &'static str,
        #[source]
        source: CoreError,
    },
    #[error("coefficient read_quant input {index} has an overlong Golomb prefix")]
    OverlongGolombPrefix { index: usize },
    #[error("coefficient read_quant input {index} overflowed during {operation}")]
    QuantOverflow {
        index: usize,
        operation: &'static str,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CoeffReadQuantState {
    is_hidden: bool,
    allow_tcq: bool,
    hr_level_avg: u32,
}

impl CoeffReadQuantState {
    pub(crate) const fn new(config: CoeffReadQuantConfig) -> Self {
        Self {
            is_hidden: config.is_hidden,
            allow_tcq: config.allow_tcq,
            hr_level_avg: config.hr_level_avg,
        }
    }

    /// Inlined for the common level below the remainder threshold, which
    /// reads nothing; the Golomb remainder stays out of line and takes the
    /// decoder by value so hot loops keep theirs in registers.
    #[inline]
    pub(crate) fn read_one(
        &mut self,
        symbols: &mut SymbolDecoder<'_>,
        index: usize,
        input: CoeffReadQuantInput,
    ) -> Result<CoeffQuantReadInput, CoeffReadQuantError> {
        let threshold = quant_threshold(index, input.max_level, self.allow_tcq)?;
        if input.level < threshold {
            return Ok(CoeffQuantReadInput { quant: input.level });
        }
        let owned = symbols.clone();
        let (state, read) = self.read_remainder(owned, index, input);
        symbols.restore_arithmetic_state(state).map_err(|source| {
            CoeffReadQuantError::LiteralRead {
                index,
                syntax: "coeff_remainder",
                source,
            }
        })?;
        read
    }

    #[inline(never)]
    fn read_remainder(
        &mut self,
        symbols: SymbolDecoder<'_>,
        index: usize,
        input: CoeffReadQuantInput,
    ) -> (
        splot_core::symbol::SymbolArithmeticState,
        Result<CoeffQuantReadInput, CoeffReadQuantError>,
    ) {
        let mut owned = symbols;
        let read = self.read_remainder_on_snapshot(index, input, &mut owned);
        (owned.arithmetic_state(), read)
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: merges the owned decoder into the cold remainder read"
    )]
    #[inline(always)]
    fn read_remainder_on_snapshot(
        &mut self,
        index: usize,
        input: CoeffReadQuantInput,
        symbols: &mut SymbolDecoder<'_>,
    ) -> Result<CoeffQuantReadInput, CoeffReadQuantError> {
        let lvl_shift = u32::from(input.entry.pos() == 0 && self.is_hidden);
        let pred_level = self.hr_level_avg >> lvl_shift;
        let m = get_msb(pred_level).clamp(MIN_M, MAX_M);
        let k = m + 1;
        let c_max = (m + 4).min(6);

        let q = read_bypass_symbol(symbols, index, c_max, "q_length", BypassSyntax::Unary)?;

        let (length, x_base) = if q == c_max {
            let prefix = read_bypass_symbol(
                symbols,
                index,
                MAX_EXP_GOLOMB_PREFIX_BITS,
                "golomb_length",
                BypassSyntax::Unary,
            )?;
            if prefix >= MAX_EXP_GOLOMB_PREFIX_BITS {
                return Err(CoeffReadQuantError::OverlongGolombPrefix { index });
            }
            let length = checked_add(index, prefix, k, "golomb length + k")?;
            let q_base = checked_shl(index, q, m, "q << m")?;
            let length_base = checked_shl(index, 1, length, "1 << length")?;
            let k_base = checked_shl(index, 1, k, "1 << k")?;
            (
                length,
                checked_add(
                    index,
                    q_base,
                    length_base
                        .checked_sub(k_base)
                        .ok_or_else(|| quant_overflow(index, "1 << length - 1 << k"))?,
                    "extended xBase",
                )?,
            )
        } else {
            (m, checked_shl(index, q, m, "q << m")?)
        };

        if length > MAX_COEFF_REM_BITS {
            return Err(quant_overflow(index, "coeff_rem literal width"));
        }
        let coeff_rem =
            read_bypass_symbol(symbols, index, length, "coeff_rem", BypassSyntax::Literal)?;
        let x = checked_add(index, x_base, coeff_rem, "xBase + coeff_rem")?;

        let shifted_x = checked_shl(index, x, lvl_shift, "x << lvlShift")?;
        let next_hr = checked_add(
            index,
            shifted_x,
            self.hr_level_avg,
            "x << lvlShift + hrLevelAvg",
        )? >> 1;
        let quant_add = checked_shl(index, x, u32::from(self.allow_tcq), "x << allowTcq")?;
        let quant = input
            .level
            .checked_add(quant_add)
            .ok_or_else(|| quant_overflow(index, "quant + x << allowTcq"))?;
        self.hr_level_avg = next_hr;

        Ok(CoeffQuantReadInput { quant })
    }
}

const fn get_msb(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        u32::BITS - 1 - value.leading_zeros()
    }
}

fn quant_threshold(
    index: usize,
    max_level: u32,
    allow_tcq: bool,
) -> Result<u32, CoeffReadQuantError> {
    let Some(threshold) = max_level.checked_sub(u32::from(allow_tcq)) else {
        return Err(CoeffReadQuantError::InvalidMaxLevel {
            index,
            max_level,
            allow_tcq,
        });
    };
    Ok(threshold)
}

#[derive(Clone, Copy)]
enum BypassSyntax {
    Literal,
    Unary,
}

impl BypassSyntax {
    fn read(self, symbols: &mut SymbolDecoder<'_>, bits: u32) -> Result<u32, CoreError> {
        match self {
            Self::Literal => symbols.read_literal(bits),
            Self::Unary => symbols.read_unary(bits),
        }
    }
}

fn read_bypass_symbol(
    symbols: &mut SymbolDecoder<'_>,
    index: usize,
    bits: u32,
    syntax: &'static str,
    kind: BypassSyntax,
) -> Result<u32, CoeffReadQuantError> {
    #[cfg(feature = "block-evidence")]
    if bits != 0 && symbols.observes_entropy() {
        symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(syntax, "", [0; 3]));
    }
    let value = kind
        .read(symbols, bits)
        .map_err(|source| CoeffReadQuantError::LiteralRead {
            index,
            syntax,
            source,
        })?;
    Ok(value)
}

fn checked_add(
    index: usize,
    lhs: u32,
    rhs: u32,
    operation: &'static str,
) -> Result<u32, CoeffReadQuantError> {
    lhs.checked_add(rhs)
        .ok_or_else(|| quant_overflow(index, operation))
}

fn checked_shl(
    index: usize,
    value: u32,
    shift: u32,
    operation: &'static str,
) -> Result<u32, CoeffReadQuantError> {
    value
        .checked_shl(shift)
        .ok_or_else(|| quant_overflow(index, operation))
}

fn quant_overflow(index: usize, operation: &'static str) -> CoeffReadQuantError {
    CoeffReadQuantError::QuantOverflow { index, operation }
}

#[cfg(test)]
#[path = "read_quant_tests.rs"]
mod tests;
