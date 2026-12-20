// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Ordinary non-FSC coefficient `read_quant` syntax.

use splot_core::symbol::SymbolDecoder;

use crate::bitstream::tile_payload::general_intra_residual::GeneralIntraResidualError as E;

const MIN_M: u32 = 1;
const MAX_M: u32 = 6;
pub const MAX_EXP_GOLOMB_PREFIX_BITS: u32 = 21;

type Res<T> = Result<T, E>;

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffReadQuantConfig {
        pub(crate) is_hidden: bool, pub(crate) allow_tcq: bool, pub(crate) hr_level_avg: u32,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffReadQuantState { is_hidden: bool, allow_tcq: bool, hr_level_avg: u32 }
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
        let lvl_shift = u32::from(pos == 0 && self.is_hidden);
        let pred = self.hr_level_avg >> lvl_shift;
        let m = (if pred == 0 {
            0
        } else {
            u32::BITS - 1 - pred.leading_zeros()
        })
        .clamp(MIN_M, MAX_M);
        let c_max = (m + 4).min(6);
        let q = read_bypass(symbols, index, c_max, "q_length", true)?;
        if q < c_max {
            let rem = read_bypass(symbols, index, m, "coeff_rem", false)?;
            let x = (q << m) + rem;
            let sx = x << lvl_shift;
            self.hr_level_avg = ((u64::from(sx) + u64::from(self.hr_level_avg)) >> 1) as u32;
            return Ok(level + (x << u32::from(self.allow_tcq)));
        }
        self.read_golomb_remainder(symbols, index, level, lvl_shift, m, q)
    }

    #[cold]
    #[inline(never)]
    fn read_golomb_remainder(
        &mut self,
        symbols: &mut SymbolDecoder<'_>,
        index: usize,
        level: u32,
        lvl_shift: u32,
        m: u32,
        q: u32,
    ) -> Res<u32> {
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
        let k = m + 1;
        let length = prefix + k;
        let x_base = (q << m) + (1u32 << length) - (1u32 << k);
        let rem = read_bypass(symbols, index, length, "coeff_rem", false)?;
        let x = x_base + rem;
        let sx = u64::from(x) << lvl_shift;
        self.hr_level_avg = ((sx + u64::from(self.hr_level_avg)) >> 1) as u32;
        let quant = u64::from(level) + (u64::from(x) << u32::from(self.allow_tcq));
        u32::try_from(quant).map_err(|_| E::QuantOverflow {
            index,
            operation: "quant + x << allowTcq",
        })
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
    res.map_err(|source| E::CoeffRemainderLiteralRead {
        index,
        syntax,
        source,
    })
}

#[cfg(test)]
#[path = "read_quant_tests.rs"]
mod tests;
