// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The § 5.20.7.27 parity hiding of a transform block.

use super::{IntraTileSyntax, Result, TransformBlock, TxType};
use splot_core::coefficient::{COEFF_BASE_RANGE, NUM_BASE_LEVELS};

/// Nonzero levels after scan index 0 that hide a parity (§ 5.20.7.27).
const PHTHRESH: usize = 4;

/// A luma block that may hide the parity of its scan index 0 level
/// (`parityHiding` of § 5.20.7.27).
#[derive(Clone, Copy, Debug)]
pub struct ParityHiding {
    tx: TransformBlock,
}

impl IntraTileSyntax {
    /// The parity hiding of `tx`, or `None` when the frame does not allow it
    /// (`allow_parity_hiding`), for chroma, and for `IDTX`.
    #[must_use]
    pub fn parity_hiding(&self, tx: &TransformBlock) -> Option<ParityHiding> {
        (self.tools.parity_hiding && tx.plane == 0 && tx.tx_type != TxType::Idtx)
            .then_some(ParityHiding { tx: *tx })
    }
}

impl ParityHiding {
    /// `Some(sumAbs1)` when the row-major adjusted `levels` make the block
    /// hide the parity of its scan index 0 level (`isHidden`): that level's
    /// magnitude must then have the parity `sumAbs1`, and the block codes
    /// half of it. `None` when the block hides nothing. The rule counts and
    /// adds the nonzero levels after scan index 0 in any order, so this walks
    /// them in raster order.
    ///
    /// # Errors
    /// Returns [`super::EncoderSyntaxError`] for an invalid transform size or
    /// a short `levels`.
    pub fn sum_abs1(&self, levels: &[i32]) -> Result<Option<u32>> {
        const SHORT: super::EncoderSyntaxError =
            super::EncoderSyntaxError::Unsupported("levels shorter than the block");
        let scan = super::coefficient_scan(&self.tx)?;
        let first = scan.first().map_or(0, |&pos| usize::from(pos));
        let (mut nonzero, mut parity) = (0, 0);
        for (pos, &level) in levels.get(..scan.len()).ok_or(SHORT)?.iter().enumerate() {
            if level == 0 || pos == first {
                continue;
            }
            nonzero += 1;
            parity ^= level
                .unsigned_abs()
                .min(NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1)
                & 1;
        }
        Ok((nonzero >= PHTHRESH).then_some(parity))
    }

    /// Whether `levels` keep the rule: they hide no parity, or the one their
    /// scan index 0 level has.
    ///
    /// # Errors
    /// As [`Self::sum_abs1`].
    pub fn holds(&self, levels: &[i32]) -> Result<bool> {
        let first = super::coefficient_scan(&self.tx)?
            .first()
            .copied()
            .unwrap_or(0);
        Ok(self.sum_abs1(levels)?.is_none_or(|sum| {
            levels
                .get(usize::from(first))
                .is_some_and(|level| level.unsigned_abs() & 1 == sum)
        }))
    }
}

#[cfg(test)]
mod tests {
    use crate::encoder_syntax::{CoeffLevels, TxType};
    use splot_decode::codec_shared::tile_payload::coeff_loop::CoeffScanEntry;
    use splot_decode::codec_shared::tile_payload::coeff_loop::sign_symbol::{
        CoeffSignReadSource, derive_coeff_sign_source,
    };

    /// `CoeffLevels::sign_has_cdf` skips the decoder rule off row 0 and
    /// column 0: no class codes a CDF sign there.
    #[test]
    fn sign_rows_only_lie_on_row_or_column_zero() {
        for tx_type in [TxType::DctDct, TxType::Idtx, TxType::VDct, TxType::HDct] {
            for hidden in [false, true] {
                let mut grid = CoeffLevels::new(32, 32, tx_type).expect("grid");
                grid.set_hidden(hidden);
                for (plane, row, col) in
                    (0..3).flat_map(|p| (0..32).flat_map(move |r| (0..32).map(move |c| (p, r, c))))
                {
                    let entry = CoeffScanEntry::new(0, 0, row, col);
                    let cdf = matches!(
                        derive_coeff_sign_source(entry, 1, grid.sign_config(plane)),
                        CoeffSignReadSource::Cdf(_)
                    );
                    assert_eq!(grid.sign_has_cdf(row, col, plane), cdf);
                }
            }
        }
    }
}
