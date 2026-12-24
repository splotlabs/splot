// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What the search asks about the luma source before a prediction exists.

use splot_recon::ReconSample;

use super::{NO_SOURCE, OUTSIDE, Result, Samples, Strided, TileSamples, dims, front, rule};
use crate::frame::by_depth;
use crate::kernels::{intra_costs, kernels, moments8x8};
use crate::motion_search::{MotionSearch, WholeVector};
use crate::padded_source::PaddedSource;

/// A luma rectangle `(x, y, width, height)`.
pub(crate) type LumaRect = (usize, usize, usize, usize);

impl Samples {
    /// The row-major residual of the luma `rect` of the source, sides at most
    /// 64, in `out`: against a reference of the search at a vector that it can
    /// read, or else against the best prediction from the source samples around
    /// `rect`. `false`, and no residual, when that prediction has no error.
    ///
    /// # Errors
    /// Returns an error when the search has another sample type.
    pub(crate) fn open_loop_residual(
        &mut self,
        rect: LumaRect,
        vector: Option<(&MotionSearch, WholeVector)>,
        out: &mut [i32],
    ) -> Result<bool> {
        let Some((motion, vector)) = vector else {
            return by_depth!(self, tile => tile.source_residual(rect, out));
        };
        let prediction = motion.samples_at(vector, rect).ok_or(OUTSIDE)?;
        let pair = self.as_ref().zip(prediction);
        by_depth!(pair.map_err(rule("motion search"))?, (tile, (prediction, stride)) => {
            let (source, source_stride) = luma(tile.source.as_deref(), rect)?;
            let size = dims((rect.2, rect.3))?;
            kernels().residual(source, source_stride, prediction, stride, size, out);
        });
        Ok(true)
    }
}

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

    /// [`Samples::open_loop_residual`] without a vector.
    fn source_residual(&mut self, rect: LumaRect, out: &mut [i32]) -> Result<bool> {
        let (source, source_stride) = luma(self.source.as_deref(), rect)?;
        let (_, _, w, h) = rect;
        let size = dims((w, h))?;
        let (plane, stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        let mid_sample = 1 << (self.workspace.info().bit_depth().bits() - 1);
        let prediction = front(&mut self.trial, w * h);
        let sad = predict_from_source((plane, stride, mid_sample), rect, prediction)?;
        if sad > 0 {
            kernels().residual(source, source_stride, prediction, w, size, out);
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

/// Writes the best of the DC, vertical, and horizontal predictions of
/// `(x, y, w, h)` from the source samples around it to `out`, in rows of `w`
/// samples, and returns its SAD.
fn predict_from_source<T: ReconSample>(
    (luma, stride, mid_sample): (&[T], usize, u16),
    (x, y, w, h): LumaRect,
    out: &mut [T],
) -> Result<u32> {
    let at = y * stride + x;
    let (mut above, mut left) = ([T::default(); 64], [T::default(); 64]);
    let (above, left) = (&mut above[..w], &mut left[..h]);
    if y > 0 {
        above.copy_from_slice(&luma[at - stride..][..w]);
    }
    if x > 0 {
        for (sample, row) in left.iter_mut().zip(luma[at - 1..].chunks(stride)) {
            *sample = row[0];
        }
    }
    let count = (if y > 0 { w } else { 0 } + if x > 0 { h } else { 0 }) as u32;
    let sum = |edge: &[T]| -> u32 { edge.iter().map(|s| u32::from(s.to_u16())).sum() };
    let dc = (sum(above) + sum(left) + count / 2)
        .checked_div(count)
        .map_or(mid_sample, |dc| dc as u16);
    let [flat, vertical, horizontal] = intra_costs((&luma[at..], stride), above, left, dc, true);
    let dc = T::try_from_u16(dc).map_err(rule("source prediction"))?;
    let mut best = flat;
    let from_above = y > 0 && vertical < best;
    if from_above {
        best = vertical;
    }
    let from_left = x > 0 && horizontal < best;
    if from_left {
        best = horizontal;
    }
    for (row, &sample) in out.chunks_exact_mut(w).zip(&*left) {
        if from_left {
            row.fill(sample);
        } else if from_above {
            row.copy_from_slice(above);
        } else {
            row.fill(dc);
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use crate::encoder_syntax::Samples;
    use splot_recon::BitDepth;

    /// Rows that brighten by `step` and columns that brighten by 1: the 8 row
    /// sums differ by `step * 16`, the 16 column sums by 8, and the column to
    /// the left is the best prediction.
    #[test]
    fn a_ramp_varies_more_between_its_rows() {
        check_ramp(BitDepth::Eight, 3);
        check_ramp(BitDepth::Ten, 8);
    }

    fn check_ramp(bit_depth: BitDepth, step: u16) {
        let plane: Vec<u16> = (0..64 * 64).map(|i| step * (i / 64) + i % 64).collect();
        let mut tile = Samples::with_luma(&plane, 64, bit_depth);
        let rect = (8, 16, 16, 8);
        let spread = |n: u64, step: u64| n * n * (n * n - 1) / 12 * step * step;
        let expected = [spread(8, u64::from(step) * 16), spread(16, 8)];
        assert_eq!(tile.luma_line_variances(rect).unwrap(), expected);

        let mut values = vec![1; 3];
        tile.luma_values(rect, &mut values).unwrap();
        let inside = |&i: &usize| (8..24).contains(&(i % 64)) && (16..24).contains(&(i / 64));
        let expected: Vec<u16> = (0..64 * 64).filter(inside).map(|i| plane[i]).collect();
        assert_eq!(values, expected);

        let mut residual = [0; 128];
        assert!(tile.open_loop_residual(rect, None, &mut residual).unwrap());
        assert_eq!(residual, core::array::from_fn(|i| 1 + i as i32 % 16));
        assert!(tile.luma_values((56, 0, 16, 8), &mut values).is_err());
    }

    /// The residual is the one of the first cheapest DC, vertical or horizontal
    /// prediction, also in the first row and column of the frame, where fewer
    /// modes have samples; a block without an error has none.
    #[test]
    fn the_residual_is_the_one_of_the_best_source_prediction() {
        check_residual(BitDepth::Eight, 1);
        check_residual(BitDepth::Ten, 5);
    }

    fn check_residual(bit_depth: BitDepth, step: usize) {
        let mut rng = crate::test_support::Rng::new(5);
        for steps in [(0, 0), (step, 0), (0, step), (step, step)] {
            let plane: Vec<u16> = (0..64 * 64)
                .map(|i| (100 + i % 64 * steps.0 + i / 64 * steps.1) as u16 + rng.below(4) as u16)
                .collect();
            let mut tile = Samples::with_luma(&plane, 64, bit_depth);
            for (x, y, w, h) in [
                (0, 0, 16, 16),
                (0, 8, 4, 16),
                (16, 0, 32, 8),
                (32, 32, 32, 32),
            ] {
                let at = |col: usize, row: usize| i32::from(plane[row * 64 + col]);
                let above = (y > 0).then(|| (x..x + w).map(|col| at(col, y - 1)));
                let left = (x > 0).then(|| (y..y + h).map(|row| at(x - 1, row)));
                let edges: Vec<i32> = (above.into_iter().flatten())
                    .chain(left.into_iter().flatten())
                    .collect();
                let count = edges.len() as i32;
                let sum = edges.iter().sum::<i32>() + count / 2;
                let dc = sum
                    .checked_div(count)
                    .unwrap_or(1 << (bit_depth.bits() - 1));
                let residual = |mode: usize| -> Vec<i32> {
                    (0..w * h)
                        .map(|i| (x + i % w, y + i / w))
                        .map(|(col, row)| {
                            at(col, row) - [dc, at(col, y.max(1) - 1), at(x.max(1) - 1, row)][mode]
                        })
                        .collect()
                };
                let best = [true, y > 0, x > 0].into_iter().enumerate();
                let best = best
                    .filter(|&(_, readable)| readable)
                    .map(|(mode, _)| residual(mode));
                let best = best.min_by_key(|r| r.iter().map(|e| e.unsigned_abs()).sum::<u32>());
                let mut out = vec![0; w * h];
                let rect = (x, y, w, h);
                assert!(tile.open_loop_residual(rect, None, &mut out).unwrap());
                assert_eq!(out, best.unwrap(), "{steps:?} {rect:?}");
            }
        }
        let mut flat = Samples::with_luma(&[90; 64 * 64], 64, bit_depth);
        let mut out = [0; 128];
        assert!(
            !flat
                .open_loop_residual((8, 16, 16, 8), None, &mut out)
                .unwrap()
        );
    }
}
