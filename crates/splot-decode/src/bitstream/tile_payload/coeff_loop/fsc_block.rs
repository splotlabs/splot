// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! FSC/IDTX transform-block coefficient decode (§ 5.20.7.27, `useFsc`).

use splot_core::symbol::SymbolDecoder;
use splot_recon::TransformClass;

use super::super::cdf::TileCdfSubset;
use super::super::cdf::block_read::row_at;
use super::super::cdf::coeff_context::coeff_base_bob_ctx;
use super::super::coeff_state::{
    CoeffBlockLines, CoeffLevelWords, CoeffNonzeroList, LEVEL_STRIDE, TileCoeffContextState,
    TileCoeffStateError,
};
use super::ordinary_pass::CoeffOrdinaryPassError;
use super::quant_state::{
    CoeffQuantStateAccumulator, CoeffQuantStateConfig, CoeffQuantStateWriteError,
    NonZeroCoeffQuantState,
};
use super::read_quant::{CoeffReadQuantConfig, CoeffReadQuantError, CoeffReadQuantState};
use super::transform_block::{LEVEL_WORD, entry_grid, entry_pos, grid_scan};
use super::{COEFF_BASE_RANGE, NUM_BASE_LEVELS, NonZeroCoeffBlockStart};

const FSC_MAX_LEVEL: u32 = NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1;
const POSITIVE_SHIFT: u32 = 26;
const NEGATIVE_SHIFT: u32 = 29;

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum CoeffFscBranchError {
        #[error("coefficient FSC scan failed: {0}")]
        Scan(#[from] CoeffOrdinaryPassError),
        #[error("coefficient FSC state error: {0}")]
        State(#[from] TileCoeffStateError),
        #[error("coefficient FSC read_quant failed: {0}")]
        ReadQuant(#[from] CoeffReadQuantError),
        #[error("coefficient FSC quant write failed: {0}")]
        QuantState(#[from] CoeffQuantStateWriteError),
    }
}

pub(crate) fn decode_fsc_transform_block(
    state: &mut TileCoeffContextState,
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    start: &NonZeroCoeffBlockStart,
    lines: &CoeffBlockLines,
    quant: &mut [i32],
) -> Result<usize, CoeffFscBranchError> {
    let seg_eob = start.coeff_count();
    let scan = grid_scan(TransformClass::TwoD, start.tx(), seg_eob)?;
    let eob = start.eob_read();
    let bob = seg_eob.checked_sub(eob).ok_or_else(|| {
        CoeffOrdinaryPassError::from(super::CoeffLoopContextError::FscScanWalkEobOutOfRange {
            eob,
            seg_eob,
        })
    })?;
    let (_, _, levels, nonzero) = state.dc_lines_and_levels(0)?;
    let block = Block {
        entries: &scan[bob..],
        bob,
        seg_eob,
        size_ctx: usize::from(start.tx().size_ctx).min(2),
    };
    let mut nonzero_len = 0;
    let result = block.decode_levels(cdfs, symbols, (levels, nonzero, &mut nonzero_len), quant);
    for &entry in nonzero.get(..nonzero_len).unwrap_or_default() {
        levels[entry_grid(entry) + LEVEL_STRIDE + 1] = 0;
    }
    let (quant_end, summary) = result?;
    state.commit_block(lines, summary.cul_level(), summary.dc_category());
    Ok(quant_end)
}

struct Block<'s> {
    entries: &'s [u32],
    bob: usize,
    seg_eob: usize,
    size_ctx: usize,
}

impl Block<'_> {
    #[cfg(feature = "block-evidence")]
    #[inline]
    fn annotate_symbol(&self, symbols: &SymbolDecoder<'_>, key: &'static str, ctx: usize) {
        if symbols.observes_entropy() {
            symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(
                key,
                "tx_size_ctx,ctx",
                [self.size_ctx as u16, ctx as u16, 0],
            ));
        }
    }

    fn decode_levels(
        &self,
        cdfs: &mut TileCdfSubset,
        symbols: &mut SymbolDecoder<'_>,
        (levels, nonzero, nonzero_len): (&mut CoeffLevelWords, &mut CoeffNonzeroList, &mut usize),
        quant: &mut [i32],
    ) -> Result<(usize, NonZeroCoeffQuantState), CoeffFscBranchError> {
        let rows = cdfs.coeff_rows_mut();
        let bob_ctx = coeff_base_bob_ctx(self.bob, self.seg_eob);
        #[cfg(feature = "block-evidence")]
        self.annotate_symbol(symbols, "coeff_base_bob", bob_ctx);
        let first = symbols.read_trusted(row_at(
            row_at(rows.coeff_base_bob(), self.size_ctx),
            bob_ctx,
        )) + 1;
        let mut carried = (usize::MAX, 0);
        for (index, &entry) in self.entries.iter().enumerate() {
            let grid = entry_grid(entry);
            let near = levels[grid + LEVEL_STRIDE] + levels[grid + 1];
            let mut level = if index == 0 {
                first
            } else {
                let ctx = (near & 0xff) as usize;
                let word = (ctx == carried.0).then_some(carried.1);
                let base = row_at(rows.coeff_base_idtx(), self.size_ctx);
                #[cfg(feature = "block-evidence")]
                self.annotate_symbol(symbols, "coeff_base_idtx", ctx);
                let (level, word) = symbols.read_trusted_carried(row_at(base, ctx), word);
                carried = (ctx, word);
                level
            };
            if level > NUM_BASE_LEVELS {
                let ctx = (((near >> 8) & 0xff) as usize).min(6);
                let br = row_at(rows.coeff_br_idtx(), self.size_ctx);
                #[cfg(feature = "block-evidence")]
                self.annotate_symbol(symbols, "coeff_br_idtx", ctx);
                level += symbols.read_trusted(row_at(br, ctx));
            }
            levels[grid + LEVEL_STRIDE + 1] = LEVEL_WORD[level as usize & 15];
            nonzero[*nonzero_len & (nonzero.len() - 1)] = entry;
            *nonzero_len += usize::from(level != 0);
        }

        let signs = row_at(rows.idtx_sign(), self.size_ctx);
        let mut read_quant = CoeffReadQuantState::new(CoeffReadQuantConfig {
            is_hidden: false,
            allow_tcq: false,
            hr_level_avg: 0,
        });
        let mut summary = CoeffQuantStateAccumulator::new(CoeffQuantStateConfig {
            is_hidden: false,
            sum_abs1: 0,
            use_tcq: false,
            lossless: false,
        });
        let (mut end, mut level_sum) = (0, 0u32);
        for &entry in nonzero.get(..*nonzero_len).unwrap_or_default() {
            let grid = entry_grid(entry);
            let at = grid + LEVEL_STRIDE + 1;
            let word = levels[at];
            let level = (word >> 16) & 0xff;
            let near = levels[grid + LEVEL_STRIDE] + levels[grid + 1] + levels[grid];
            let signc =
                ((near >> POSITIVE_SHIFT) & 7) as i32 - ((near >> NEGATIVE_SHIFT) & 7) as i32;
            let ctx = match signc {
                3.. => 5,
                1..=2 => 1,
                0 => 0,
                -2..=-1 => 2,
                _ => 6,
            };
            let ctx = ctx
                + if level > COEFF_BASE_RANGE && ctx != 0 {
                    2
                } else {
                    0
                };
            #[cfg(feature = "block-evidence")]
            self.annotate_symbol(symbols, "idtx_sign", ctx);
            let sign = symbols.read_trusted(row_at(signs, ctx)) != 0;
            levels[at] = word | 1 << if sign { NEGATIVE_SHIFT } else { POSITIVE_SHIFT };
            let pos = entry_pos(entry);
            let magnitude = if level < FSC_MAX_LEVEL {
                level
            } else {
                let index = (entry >> 22) as usize - self.bob;
                let value = read_quant.read_remainder(symbols, index, pos, level)?;
                summary.quant_magnitude(index, value, false)?
            };
            if pos == 0 {
                summary.set_dc_sign(sign);
            }
            level_sum += magnitude;
            let mag = magnitude as i32;
            if let Some(slot) = quant.get_mut(pos) {
                *slot = if sign { -mag } else { mag };
                end = end.max(pos + 1);
            }
        }
        Ok((
            end,
            NonZeroCoeffQuantState::from_accumulator(summary.with_cul_level(level_sum)),
        ))
    }
}

#[cfg(test)]
#[path = "fsc_block_tests.rs"]
mod tests;
