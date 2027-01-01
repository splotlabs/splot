// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What the search asks about the luma source before a prediction exists.

use splot_recon::ReconSample;

use super::{NO_SOURCE, OUTSIDE, Result, Samples, Strided, TileSamples, dims, rule};
use crate::frame::by_depth;
use crate::kernels::{
    PartitionProjection, kernels, luma_projection_scores, moments8x8, source_intra,
};
use crate::motion_search::{MotionSearch, WholeVector};
use crate::padded_source::PaddedSource;

/// A luma rectangle `(x, y, width, height)`.
pub(crate) type LumaRect = (usize, usize, usize, usize);
/// `8x8` `(sum, sum_sq)` moments for `Cb` and `Cr` plus chroma subsampling `(sub_x, sub_y)`.
pub(crate) type ChromaMoments = ([[(u64, u64); 64]; 2], (u8, u8));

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
            kernels().residual(
                Some(tile.backend),
                (source, source_stride),
                (prediction, stride),
                size,
                out,
            );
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
        crate::kernels::encode_simd!(Some(self.backend), simd => {
            for (cell, moments) in moments[..cells * cells].iter_mut().enumerate() {
                let (row, col) = (cell / cells * 8, cell % cells * 8);
                *moments = moments8x8(simd, &luma[row * stride + col..], stride);
            }
        });
        Ok(moments)
    }

    /// 8x8 `(sum, sum_sq)` moments for `Cb` and `Cr` inside luma `(x, y, side)`,
    /// scaled by chroma subsampling `(sub_x, sub_y)`; `None` for Monochrome.
    pub(crate) fn chroma_moments(
        &self,
        (x, y, side): (usize, usize, usize),
    ) -> Result<Option<ChromaMoments>> {
        let source = self.source.as_deref().ok_or(NO_SOURCE)?;
        let [_, Some(cb_view), Some(cr_view)] = source.views() else {
            return Ok(None);
        };
        let (sub_x, sub_y) = source.subsampling();
        let (_, _, luma_w, luma_h) = source.luma();
        let (cw_max, ch_max) = (luma_w.div_ceil(1 << sub_x), luma_h.div_ceil(1 << sub_y));
        let (cx, cy) = (x >> sub_x, y >> sub_y);
        let (bw, bh) = (side >> sub_x, side >> sub_y);
        let (cw, ch) = (bw / 8, bh / 8);
        let (cb_stride, cr_stride) = (cb_view.stride_samples(), cr_view.stride_samples());
        if cw == 0 || ch == 0 || cw * ch > 64 || cx + cw * 8 > cw_max || cy + ch * 8 > ch_max {
            return Ok(None);
        }
        let (cb_samples, cr_samples) = (cb_view.samples(), cr_view.samples());
        let cb_need = (cy + ch * 8 - 1) * cb_stride + (cx + cw * 8);
        let cr_need = (cy + ch * 8 - 1) * cr_stride + (cx + cw * 8);
        if cb_stride < cx + cw * 8
            || cr_stride < cx + cw * 8
            || cb_need > cb_samples.len()
            || cr_need > cr_samples.len()
        {
            return Err(OUTSIDE);
        }
        let mut out = [[(0u64, 0u64); 64]; 2];
        crate::kernels::encode_simd!(Some(self.backend), simd => {
            for r in 0..ch {
                for c in 0..cw {
                    let idx = r * cw + c;
                    let cb_off = (cy + r * 8) * cb_stride + (cx + c * 8);
                    let cr_off = (cy + r * 8) * cr_stride + (cx + c * 8);
                    out[0][idx] = moments8x8(simd, &cb_samples[cb_off..], cb_stride);
                    out[1][idx] = moments8x8(simd, &cr_samples[cr_off..], cr_stride);
                }
            }
        });
        Ok(Some((out, (sub_x, sub_y))))
    }

    /// The variance of the row sums and of the column sums of the luma `rect`
    /// of the source, sides at most 64, each times the squared count of sums.
    pub(crate) fn luma_line_variances(&self, rect: LumaRect) -> Result<[u64; 2]> {
        let (luma, stride) = luma(self.source.as_deref(), rect)?;
        let (_, _, w, h) = rect;
        Ok(crate::kernels::line_variances(
            self.backend,
            luma,
            stride,
            (w, h),
        ))
    }

    /// 1D strip-projection scores across rows and columns of `rect`, or `None`
    /// when `rect` falls outside `8 <= min` and `max <= 128` or outside storage.
    pub(crate) fn luma_projection_scores(&self, rect: LumaRect) -> Option<PartitionProjection> {
        let source = self.source.as_deref()?;
        let (plane, stride, width, height) = source.luma();
        let (x, y, w, h) = rect;
        if w == 0 || h == 0 || x + w > width || y + h > height {
            return None;
        }
        luma_projection_scores(self.backend, &plane[y * stride + x..], stride, (w, h))
    }

    /// The row-major values of the luma `rect` of the source in `out`.
    pub(crate) fn luma_values(&self, rect: LumaRect, out: &mut Vec<u16>) -> Result<()> {
        let (luma, stride) = luma(self.source.as_deref(), rect)?;
        let (_, _, w, h) = rect;
        crate::kernels::luma_values(self.backend, luma, stride, (w, h), out);
        Ok(())
    }

    /// [`Samples::open_loop_residual`] without a vector.
    fn source_residual(&mut self, rect: LumaRect, out: &mut [i32]) -> Result<bool> {
        luma(self.source.as_deref(), rect)?;
        let (x, y, w, h) = rect;
        let size = dims((w, h))?;
        let (plane, stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        let mid = 1 << (self.workspace.info().bit_depth().bits() - 1);
        Ok(source_intra(self.backend, (plane, stride, mid), (x, y), size, out) > 0)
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
                (0, 0, 64, 64),
                (3, 5, 4, 4),
                (7, 9, 8, 4),
                (0, 1, 64, 4),
                (1, 0, 4, 64),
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
        let mut out = [123; 128];
        assert!(
            !flat
                .open_loop_residual((8, 16, 16, 8), None, &mut out)
                .unwrap()
        );
        assert_eq!(out, [123; 128]);
    }

    /// Strip-projection scores and `chroma_moments` match scalar oracles across
    /// 8-bit/10-bit blocks up to 128x128 and all chroma formats.
    #[test]
    fn luma_projection_scores_and_chroma_moments_match_oracle() {
        use crate::padded_source::Source;
        use crate::{Config, SourceFrame};
        use splot_recon::PixelFormat;

        fn scalar_proj(
            plane: &[u16],
            stride: usize,
            (width, height): (usize, usize),
        ) -> [Vec<u64>; 2] {
            let step = if height > 64 { 2 } else { 1 };
            let rsums: Vec<u64> = (0..height / step)
                .map(|row| {
                    plane[row * step * stride..row * step * stride + width]
                        .iter()
                        .map(|&v| u64::from(v))
                        .sum()
                })
                .collect();
            let cstep = if width > 64 { 2 } else { 1 };
            let csums: Vec<u64> = (0..width / cstep)
                .map(|col| {
                    (0..height / step)
                        .map(|row| {
                            (0..cstep)
                                .map(|dc| u64::from(plane[row * step * stride + col * cstep + dc]))
                                .sum::<u64>()
                        })
                        .sum()
                })
                .collect();
            let axis = |sums: &[u64]| {
                let chunk = sums.len() / 8;
                let band: [u128; 8] = core::array::from_fn(|idx| {
                    sums[idx * chunk..(idx + 1) * chunk]
                        .iter()
                        .map(|&v| u128::from(v))
                        .sum()
                });
                let total: u128 = band.iter().sum();
                let sq = total * total;
                let h0 = band[0] + band[1] + band[2] + band[3];
                let h1 = total - h0;
                let (left, mid, right) = (
                    band[0] + band[1],
                    band[2] + band[3] + band[4] + band[5],
                    band[6] + band[7],
                );
                let (a1, a2) = (band[1] + band[2], band[3] + band[4] + band[5] + band[6]);
                let (b1, b2) = (band[1] + band[2] + band[3] + band[4], band[5] + band[6]);
                vec![
                    (2 * (h0 * h0 + h1 * h1)).saturating_sub(sq) as u64,
                    (4 * left * left + 2 * mid * mid + 4 * right * right).saturating_sub(sq) as u64,
                    (8 * band[0] * band[0] + 4 * a1 * a1 + 2 * a2 * a2 + 8 * band[7] * band[7])
                        .saturating_sub(sq) as u64,
                    (8 * band[0] * band[0] + 2 * b1 * b1 + 4 * b2 * b2 + 8 * band[7] * band[7])
                        .saturating_sub(sq) as u64,
                ]
            };
            [axis(&rsums), axis(&csums)]
        }

        let mut rng = crate::test_support::Rng::new(19);
        for (depth, mask) in [(BitDepth::Eight, 255u16), (BitDepth::Ten, 1023u16)] {
            let plane: Vec<u16> = (0..128 * 128)
                .map(|_| rng.below(u64::from(mask) + 1) as u16)
                .collect();
            let tile = Samples::with_luma(&plane, 128, depth);
            assert!(tile.luma_projection_scores((0, 0, 4, 8)).is_none());
            for (width, height) in [
                (8, 8),
                (16, 8),
                (32, 16),
                (64, 64),
                (128, 64),
                (64, 128),
                (128, 128),
            ] {
                let got = tile.luma_projection_scores((0, 0, width, height)).unwrap();
                let exp = scalar_proj(&plane, 128, (width, height));
                assert_eq!(got.two_way, [exp[0][0], exp[1][0]], "{width}x{height}");
                assert_eq!(got.three_way, [exp[0][1], exp[1][1]], "{width}x{height}");
                assert_eq!(got.four_a, [exp[0][2], exp[1][2]], "{width}x{height}");
                assert_eq!(got.four_b, [exp[0][3], exp[1][3]], "{width}x{height}");
            }
        }

        for (fmt, expected_sub) in [
            (PixelFormat::Yuv420, Some((1, 1))),
            (PixelFormat::Yuv422, Some((1, 0))),
            (PixelFormat::Yuv444, Some((0, 0))),
            (PixelFormat::Monochrome, None),
        ] {
            let mut cfg = Config::new(64, 64);
            cfg.chroma = fmt;
            let sizes = cfg.plane_sizes().unwrap();
            let planes: [Vec<u16>; 3] = core::array::from_fn(|p| match p {
                0 => vec![128; sizes[0].width() * sizes[0].height()],
                1 => (0..sizes.get(1).map_or(0, |s| s.width() * s.height()))
                    .map(|i| {
                        if i / sizes[1].width() < sizes[1].height() / 2 {
                            80
                        } else {
                            180
                        }
                    })
                    .collect(),
                _ => vec![200; sizes.get(2).map_or(0, |s| s.width() * s.height())],
            });
            let frame = SourceFrame::new(&cfg, 0, planes).unwrap();
            let mut tile = Samples::with_luma(&vec![128; 64 * 64], 64, BitDepth::Eight);
            tile.set_source(&Source::new(&frame, fmt, 72, 72)).unwrap();
            let got = tile.chroma_moments((0, 0, 64)).unwrap();
            assert_eq!(got.map(|(_, s)| s), expected_sub, "{fmt:?}");
            if let Some(([cb, [cr0, ..]], (sx, sy))) = got {
                let cells = ((64 >> sx) / 8) * ((64 >> sy) / 8);
                assert_eq!(cr0, (200 * 64, 200 * 200 * 64));
                assert_eq!(cb[0], (80 * 64, 80 * 80 * 64));
                assert_eq!(cb[cells - 1], (180 * 64, 180 * 180 * 64));
            }
        }
    }
}
