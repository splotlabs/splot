// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The § 5.20.7.27 parity hiding of a transform block.

use super::{IntraTileSyntax, Result, TransformBlock, TxType};
use fearless_simd::{SimdBase as _, SimdInt as _, i32x8, u32x8};
use splot_core::coefficient::{COEFF_BASE_RANGE, NUM_BASE_LEVELS};

/// A luma block that may hide the parity of its scan index 0 level
/// (`parityHiding` of § 5.20.7.27).
#[derive(Clone, Copy, Debug)]
pub struct ParityHiding {
    tx_size: usize,
    backend: splot_core::simd::SimdBackend,
}

impl IntraTileSyntax {
    /// The parity hiding of `tx`, or `None` when the frame does not allow it
    /// (`allow_parity_hiding`), for chroma, and for `IDTX`.
    #[must_use]
    pub fn parity_hiding(&self, tx: &TransformBlock) -> Option<ParityHiding> {
        (self.tools.parity_hiding && tx.plane == 0 && tx.tx_type != TxType::Idtx).then_some(
            ParityHiding {
                tx_size: tx.tx_size,
                backend: self.samples.backend(),
            },
        )
    }
}

impl ParityHiding {
    pub(crate) const MIN_AC: u32 = 4;
    pub(crate) const MAX_AC: u32 = NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1;

    /// `Some(sumAbs1)` when the row-major adjusted `levels` make the block
    /// hide the parity of its scan index 0 level (`isHidden`): that level's
    /// magnitude must then have the parity `sumAbs1`, and the block codes
    /// half of it. `None` when the block hides nothing. Each scan starts at DC and
    /// spans a multiple of eight coefficients. Sum in raster order and remove
    /// the DC term once at the end.
    ///
    /// # Errors
    /// Returns [`super::EncoderSyntaxError`] for an invalid transform size or
    /// a short `levels`.
    pub fn sum_abs1(&self, levels: &[i32]) -> Result<Option<u32>> {
        const SHORT: super::EncoderSyntaxError =
            super::EncoderSyntaxError::Unsupported("levels shorter than the block");
        let (w, h) = super::tx_log2(self.tx_size)?;
        let levels = levels.get(..1 << (w.min(5) + h.min(5))).ok_or(SHORT)?;
        let dc = levels[0].unsigned_abs();
        let (nonzero, sum) = crate::kernels::encode_simd!(Some(self.backend), simd => {
            let mut count = u32x8::splat(simd, 0);
            let mut sum = count;
            for row in levels.as_chunks::<8>().0 {
                let level = i32x8::load_array_ref(simd, row).unsigned_abs();
                count += level.min(1);
                sum += level.min(Self::MAX_AC);
            }
            (count.reduce_sum(), sum.reduce_sum())
        });
        Ok((nonzero - dc.min(1) >= Self::MIN_AC).then_some((sum - dc.min(Self::MAX_AC)) & 1))
    }

    /// Whether `levels` keep the rule: they hide no parity, or the one their
    /// scan index 0 level has.
    ///
    /// # Errors
    /// As [`Self::sum_abs1`].
    pub fn holds(&self, levels: &[i32]) -> Result<bool> {
        Ok(self
            .sum_abs1(levels)?
            .is_none_or(|sum| levels[0].unsigned_abs() & 1 == sum))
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
