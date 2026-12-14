// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Ordinary non-FSC coefficient `read_quant` syntax.

use splot_core::Error as CoreError;
use splot_core::symbol::SymbolDecoder;

const MIN_M: u32 = 1;
const MAX_M: u32 = 6;
const MAX_COEFF_REM_BITS: u32 = 32;
pub const MAX_EXP_GOLOMB_PREFIX_BITS: u32 = 21;

type Res<T> = Result<T, CoeffReadQuantError>;
use CoeffReadQuantError as E;

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffReadQuantConfig {
        pub(crate) is_hidden: bool, pub(crate) allow_tcq: bool, pub(crate) hr_level_avg: u32,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffReadQuantState { is_hidden: bool, allow_tcq: bool, hr_level_avg: u32 }
}

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum CoeffReadQuantError {
        #[error("coefficient read_quant input {index} has invalid maxLevel {max_level}")]
        InvalidMaxLevel { index: usize, max_level: u32, allow_tcq: bool },
        #[error("coefficient read_quant input {index} literal read failed for {syntax}: {source}")]
        LiteralRead { index: usize, syntax: &'static str, #[source] source: CoreError },
        #[error("coefficient read_quant input {index} has an overlong Golomb prefix")]
        OverlongGolombPrefix { index: usize },
        #[error("coefficient read_quant input {index} overflowed during {operation}")]
        QuantOverflow { index: usize, operation: &'static str },
    }
}

impl CoeffReadQuantState {
    pub(crate) const fn new(c: CoeffReadQuantConfig) -> Self {
        Self {
            is_hidden: c.is_hidden,
            allow_tcq: c.allow_tcq,
            hr_level_avg: c.hr_level_avg,
        }
    }

    #[inline]
    pub(crate) fn read_one(
        &mut self,
        symbols: &mut SymbolDecoder<'_>,
        index: usize,
        pos: usize,
        level: u32,
        max_level: u32,
    ) -> Res<u32> {
        let thresh =
            max_level
                .checked_sub(u32::from(self.allow_tcq))
                .ok_or(E::InvalidMaxLevel {
                    index,
                    max_level,
                    allow_tcq: self.allow_tcq,
                })?;
        if level < thresh {
            Ok(level)
        } else {
            self.read_remainder(symbols, index, pos, level)
        }
    }

    #[inline(never)]
    pub(crate) fn read_remainder(
        &mut self,
        symbols: &mut SymbolDecoder<'_>,
        index: usize,
        pos: usize,
        level: u32,
    ) -> Res<u32> {
        let ov = |operation| E::QuantOverflow { index, operation };
        let lvl_shift = u32::from(pos == 0 && self.is_hidden);
        let pred = self.hr_level_avg >> lvl_shift;
        let m = (if pred == 0 {
            0
        } else {
            u32::BITS - 1 - pred.leading_zeros()
        })
        .clamp(MIN_M, MAX_M);
        let (k, c_max) = (m + 1, (m + 4).min(6));
        let q = read_bypass(symbols, index, c_max, "q_length", true)?;

        let (length, x_base) = if q == c_max {
            let prefix = read_bypass(
                symbols,
                index,
                MAX_EXP_GOLOMB_PREFIX_BITS,
                "golomb_length",
                true,
            )?;
            if prefix >= MAX_EXP_GOLOMB_PREFIX_BITS {
                return Err(E::OverlongGolombPrefix { index });
            }
            let length = prefix
                .checked_add(k)
                .ok_or_else(|| ov("golomb length + k"))?;
            let q_base = q.checked_shl(m).ok_or_else(|| ov("q << m"))?;
            let len_base = 1u32.checked_shl(length).ok_or_else(|| ov("1 << length"))?;
            let k_base = 1u32.checked_shl(k).ok_or_else(|| ov("1 << k"))?;
            let diff = len_base
                .checked_sub(k_base)
                .ok_or_else(|| ov("1 << length - 1 << k"))?;
            (
                length,
                q_base
                    .checked_add(diff)
                    .ok_or_else(|| ov("extended xBase"))?,
            )
        } else {
            (m, q.checked_shl(m).ok_or_else(|| ov("q << m"))?)
        };

        if length > MAX_COEFF_REM_BITS {
            return Err(ov("coeff_rem literal width"));
        }
        let rem = read_bypass(symbols, index, length, "coeff_rem", false)?;
        let x = x_base
            .checked_add(rem)
            .ok_or_else(|| ov("xBase + coeff_rem"))?;
        let sx = x
            .checked_shl(lvl_shift)
            .ok_or_else(|| ov("x << lvlShift"))?;
        let next_hr = sx
            .checked_add(self.hr_level_avg)
            .ok_or_else(|| ov("x << lvlShift + hrLevelAvg"))?
            >> 1;
        let q_add = x
            .checked_shl(u32::from(self.allow_tcq))
            .ok_or_else(|| ov("x << allowTcq"))?;
        let quant = level
            .checked_add(q_add)
            .ok_or_else(|| ov("quant + x << allowTcq"))?;
        self.hr_level_avg = next_hr;
        Ok(quant)
    }
}

fn read_bypass(
    symbols: &mut SymbolDecoder<'_>,
    index: usize,
    bits: u32,
    syntax: &'static str,
    unary: bool,
) -> Res<u32> {
    #[cfg(feature = "block-evidence")]
    if bits != 0 && symbols.observes_entropy() {
        symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(syntax, "", [0; 3]));
    }
    let res = if unary {
        symbols.read_unary(bits)
    } else {
        symbols.read_literal(bits)
    };
    res.map_err(|source| E::LiteralRead {
        index,
        syntax,
        source,
    })
}

#[cfg(test)]
#[path = "read_quant_tests.rs"]
mod tests;
