// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What the search asks about the luma source before a prediction exists.

use splot_recon::ReconSample;

use super::{NO_SOURCE, OUTSIDE, Result, Strided, TileSamples, dims, front};
use crate::kernels::{BlockDims, kernels, moments8x8};
use crate::motion_search::MotionSearch;
use crate::padded_source::PaddedSource;

/// A luma rectangle `(x, y, width, height)`.
pub(crate) type LumaRect = (usize, usize, usize, usize);

impl TileSamples {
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
                *sum += u32::from(sample);
                *col += u32::from(sample);
            }
        }
        let total: u64 = rows.iter().copied().map(u64::from).sum();
        Ok([&rows[..h], &cols[..w]].map(|sums| {
            let squares: u64 = sums.iter().map(|&sum| u64::from(sum).pow(2)).sum();
            (sums.len() as u64 * squares).saturating_sub(total * total)
        }))
    }

    /// Whether the luma `rect` of the source stays within `tolerance` of its
    /// first sample.
    pub(crate) fn is_flat_luma(&self, rect: LumaRect, tolerance: u16) -> Result<bool> {
        let (luma, stride) = luma(self.source.as_deref(), rect)?;
        let (first, (_, _, w, h)) = (luma[0], rect);
        Ok(luma.chunks(stride).take(h).all(|row| {
            row[..w]
                .iter()
                .all(|sample| sample.abs_diff(first) <= tolerance)
        }))
    }

    /// The row-major values of the luma `rect` of the source in `out`.
    pub(crate) fn luma_values(&self, rect: LumaRect, out: &mut Vec<u16>) -> Result<()> {
        let (luma, stride) = luma(self.source.as_deref(), rect)?;
        let (_, _, w, h) = rect;
        out.clear();
        for row in luma.chunks(stride).take(h) {
            out.extend_from_slice(&row[..w]);
        }
        Ok(())
    }

    /// The row-major residual of the luma square `(x, y, side)` of the source
    /// in `out`: against the open-loop prediction of `motion`, or else against
    /// the best prediction from the source samples around the square.
    pub(crate) fn open_loop_residual(
        &mut self,
        (x, y, side): (usize, usize, usize),
        motion: Option<&MotionSearch>,
        out: &mut [i32],
    ) -> Result<()> {
        let rect = (x, y, side, side);
        let source = luma(self.source.as_deref(), rect)?;
        let size = dims((side, side))?;
        let (prediction, stride) =
            if let Some(found) = motion.and_then(|motion| motion.open_loop_prediction(rect)) {
                found
            } else {
                let (plane, stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
                let mid_sample = 1 << (self.workspace.info().bit_depth().bits() - 1);
                let samples = (plane, stride, mid_sample);
                let best = predict_from_source(
                    samples,
                    (x, y, side),
                    size,
                    front(&mut self.trial, 3 * side * side),
                );
                (best, side)
            };
        kernels().residual(source.0, source.1, prediction, stride, size, out);
        Ok(())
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

/// The best of the DC, vertical, and horizontal predictions of `(x, y, s)` from
/// the source samples around it, in rows of `s` samples.
fn predict_from_source<'a>(
    (luma, stride, mid_sample): (&[u16], usize, u16),
    (x, y, s): (usize, usize, usize),
    dims: BlockDims,
    predictions: &'a mut [u16],
) -> &'a [u16] {
    let above = (y > 0).then(|| &luma[(y - 1) * stride + x..][..s]);
    let left = |row: usize| luma[(y + row) * stride + x - 1];
    let edges = [
        above.map(|above| above.iter().copied().map(u32::from).sum::<u32>()),
        (x > 0).then(|| (0..s).map(|row| u32::from(left(row))).sum()),
    ];
    let count = (edges.iter().flatten().count() * s) as u32;
    let dc = (edges.iter().flatten().sum::<u32>() + count / 2)
        .checked_div(count)
        .map_or(mid_sample, |dc| dc as u16);
    let mut best = (u32::MAX, 0);
    for (mode, block) in predictions.chunks_exact_mut(s * s).take(3).enumerate() {
        match (mode, above) {
            (0, _) => block.fill(dc),
            (1, Some(above)) => {
                for row in block.chunks_exact_mut(s) {
                    row.copy_from_slice(above);
                }
            }
            (2, _) if x > 0 => {
                for (y, row) in block.chunks_exact_mut(s).enumerate() {
                    row.fill(left(y));
                }
            }
            _ => continue,
        }
        let sad = kernels().sad(&luma[y * stride + x..], stride, block, s, dims);
        best = best.min((sad, mode));
    }
    &predictions[best.1 * s * s..][..s * s]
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

        for (tolerance, flat) in [(7 * 8 + 15, true), (7 * 8 + 14, false)] {
            assert_eq!(tile.is_flat_luma(rect, tolerance).unwrap(), flat);
        }
        let mut values = vec![1; 3];
        tile.luma_values(rect, &mut values).unwrap();
        let inside = |&i: &usize| (8..24).contains(&(i % 64)) && (16..24).contains(&(i / 64));
        let expected: Vec<u16> = (0..64 * 64).filter(inside).map(|i| plane[i]).collect();
        assert_eq!(values, expected);

        let mut residual = [0; 64];
        tile.open_loop_residual((8, 16, 8), None, &mut residual)
            .unwrap();
        assert_eq!(residual, core::array::from_fn(|i| 1 + i as i32 % 8));
        assert!(tile.luma_values((56, 0, 16, 8), &mut values).is_err());
    }
}
