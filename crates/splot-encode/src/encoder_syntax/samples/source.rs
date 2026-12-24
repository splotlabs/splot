// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What the search asks about the luma source before a prediction exists.

use splot_recon::ReconSample;

use super::{NO_SOURCE, OUTSIDE, Result, Strided, TileSamples, dims, front, rule};
use crate::kernels::{BlockDims, kernels, moments8x8};
use crate::motion_search::{MotionSearch, WholeVector};
use crate::padded_source::PaddedSource;

/// A luma rectangle `(x, y, width, height)`.
pub(crate) type LumaRect = (usize, usize, usize, usize);

impl<T: ReconSample> TileSamples<T> {
    /// The sum and the sum of squares of each 8x8 cell of the luma square
    /// `(x, y, side)` of the source, sides at most 64, in raster order.
    pub(crate) fn luma_moments(
        &self,
        (x, y, side): (usize, usize, usize),
    ) -> Result<[(u64, u64); 64]> {
        let (luma, stride) = luma(self.source.as_deref(), (x, y, side, side))?;
        let cells = side / 8;
        let mut moments = [(0, 0); 64];
        for (cell, moments) in moments[..cells * cells].iter_mut().enumerate() {
            let (row, col) = (cell / cells * 8, cell % cells * 8);
            *moments = moments8x8(&luma[row * stride + col..], stride);
        }
        Ok(moments)
    }

    /// The variance of the row sums and of the column sums of the luma `rect`
    /// of the source, sides at most 64, each times the squared count of sums.
    pub(crate) fn luma_line_variances(&self, rect: LumaRect) -> Result<[u64; 2]> {
        let (luma, stride) = luma(self.source.as_deref(), rect)?;
        let (_, _, w, h) = rect;
        let (mut rows, mut cols) = ([0u32; 64], [0u32; 64]);
        for (sum, row) in rows[..h].iter_mut().zip(luma.chunks(stride)) {
            for (col, &sample) in cols[..w].iter_mut().zip(row) {
                *sum += u32::from(sample.to_u16());
                *col += u32::from(sample.to_u16());
            }
        }
        let total: u64 = rows.iter().copied().map(u64::from).sum();
        Ok([&rows[..h], &cols[..w]].map(|sums| {
            let squares: u64 = sums.iter().map(|&sum| u64::from(sum).pow(2)).sum();
            (sums.len() as u64 * squares).saturating_sub(total * total)
        }))
    }

    /// The row-major values of the luma `rect` of the source in `out`.
    pub(crate) fn luma_values(&self, rect: LumaRect, out: &mut Vec<u16>) -> Result<()> {
        let (luma, stride) = luma(self.source.as_deref(), rect)?;
        let (_, _, w, h) = rect;
        out.clear();
        for row in luma.chunks(stride).take(h) {
            out.extend(row[..w].iter().map(|sample| sample.to_u16()));
        }
        Ok(())
    }

    /// The row-major residual of the luma `rect` of the source in `out`: against
    /// a reference of the search at a vector that it can read, or else against
    /// the best prediction from the source samples around `rect`. `false`, and
    /// no residual, when that prediction has no error.
    pub(crate) fn open_loop_residual(
        &mut self,
        rect: LumaRect,
        vector: Option<(&MotionSearch, WholeVector)>,
        out: &mut [i32],
    ) -> Result<bool> {
        let (source, source_stride) = luma(self.source.as_deref(), rect)?;
        let (_, _, w, h) = rect;
        let size = dims((w, h))?;
        if let Some((motion, vector)) = vector {
            let (prediction, stride) = motion.samples_at(vector, rect).ok_or(OUTSIDE)?;
            kernels().residual(source, source_stride, prediction, stride, size, out);
            return Ok(true);
        }
        let (plane, stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        let mid_sample = 1 << (self.workspace.info().bit_depth().bits() - 1);
        let predictions = front(&mut self.trial, 3 * w * h);
        let samples = (plane, stride, mid_sample);
        let (sad, best) = predict_from_source(samples, rect, size, predictions)?;
        if sad > 0 {
            kernels().residual(source, source_stride, best, w, size, out);
        }
        Ok(sad > 0)
    }
}

/// The luma samples of `source` from the top left of `rect` on, and their
/// stride.
pub(super) fn luma<T: ReconSample>(
    source: Option<&PaddedSource<T>>,
    (x, y, w, h): LumaRect,
) -> Result<Strided<'_, T>> {
    let (luma, stride, width, height) = source.ok_or(NO_SOURCE)?.luma();
    if w == 0 || h == 0 || x + w > width || y + h > height {
        return Err(OUTSIDE);
    }
    Ok((&luma[y * stride + x..], stride))
}

/// The best of the DC, vertical, and horizontal predictions of `(x, y, w, h)`
/// from the source samples around it, in rows of `w` samples, after its SAD.
fn predict_from_source<'a, T: ReconSample>(
    (luma, stride, mid_sample): (&[T], usize, u16),
    (x, y, w, h): LumaRect,
    dims: BlockDims,
    predictions: &'a mut [T],
) -> Result<(u32, &'a [T])> {
    let above = (y > 0).then(|| &luma[(y - 1) * stride + x..][..w]);
    let left = |row: usize| luma[(y + row) * stride + x - 1];
    let edges = [
        above.map(|above| above.iter().map(|s| u32::from(s.to_u16())).sum::<u32>()),
        (x > 0).then(|| (0..h).map(|row| u32::from(left(row).to_u16())).sum()),
    ];
    let count = (if y > 0 { w } else { 0 } + if x > 0 { h } else { 0 }) as u32;
    let dc = (edges.iter().flatten().sum::<u32>() + count / 2)
        .checked_div(count)
        .map_or(mid_sample, |dc| dc as u16);
    let dc = T::try_from_u16(dc).map_err(rule("source prediction"))?;
    let mut best = (u32::MAX, 0);
    for (mode, block) in predictions.chunks_exact_mut(w * h).take(3).enumerate() {
        match (mode, above) {
            (0, _) => block.fill(dc),
            (1, Some(above)) => {
                for row in block.chunks_exact_mut(w) {
                    row.copy_from_slice(above);
                }
            }
            (2, _) if x > 0 => {
                for (y, row) in block.chunks_exact_mut(w).enumerate() {
                    row.fill(left(y));
                }
            }
            _ => continue,
        }
        let sad = kernels().sad(&luma[y * stride + x..], stride, block, w, dims);
        best = best.min((sad, mode));
    }
    Ok((best.0, &predictions[best.1 * w * h..][..w * h]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_recon::BitDepth;

    /// Rows that brighten by 8 and columns that brighten by 1: the 8 row sums
    /// differ by 8 * 16, the 16 column sums by 8, and the column to the left
    /// is the best prediction.
    #[test]
    fn a_ramp_varies_more_between_its_rows() {
        let plane: Vec<u16> = (0..64 * 64).map(|i| 8 * (i / 64) + i % 64).collect();
        let mut tile = TileSamples::with_luma(&plane, 64, BitDepth::Ten);
        let rect = (8, 16, 16, 8);
        let spread = |n: u64, step: u64| n * n * (n * n - 1) / 12 * step * step;
        let expected = [spread(8, 8 * 16), spread(16, 8)];
        assert_eq!(tile.luma_line_variances(rect).unwrap(), expected);

        let mut values = vec![1; 3];
        tile.luma_values(rect, &mut values).unwrap();
        let inside = |&i: &usize| (8..24).contains(&(i % 64)) && (16..24).contains(&(i / 64));
        let expected: Vec<u16> = (0..64 * 64).filter(inside).map(|i| plane[i]).collect();
        assert_eq!(values, expected);

        let mut residual = [0; 128];
        assert!(tile.open_loop_residual(rect, None, &mut residual).unwrap());
        assert_eq!(residual, core::array::from_fn(|i| 1 + i as i32 % 16));
        let mut flat = TileSamples::with_luma(&[90; 64 * 64], 64, BitDepth::Ten);
        assert!(!flat.open_loop_residual(rect, None, &mut residual).unwrap());
        assert!(tile.luma_values((56, 0, 16, 8), &mut values).is_err());
    }
}
