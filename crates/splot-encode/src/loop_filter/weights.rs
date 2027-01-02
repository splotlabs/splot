// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-block XPSNR spatial visual-sensitivity weights for in-loop filter RDO.

use splot_core::simd::SimdBackend;
use splot_recon::{BitDepth, PlaneSlice, ReconSample};

use crate::kernels::activity::{ActivityFilter, activity_sums};
use crate::kernels::sse_blocks;

const UHD: f64 = 3840.0 * 2160.0;
const MAX_FINE_SAMPLES: usize = 2048 * 1152;
const MAX_LIMITED_SAMPLES: usize = 640 * 480;
const MIN_WEIGHT_Q8: u16 = 64;
const MAX_WEIGHT_Q8: u16 = 1024;
pub(super) const UNIT_WEIGHT_Q8: u32 = 256;

/// Spatial visual-sensitivity weights in Q8 (active-frame mean normalized to
/// `256`) on the XPSNR luma block grid.
#[derive(Clone, Debug)]
pub(super) struct VisualWeights {
    width: usize,
    height: usize,
    block: usize,
    cols: usize,
    rows: usize,
    weights_q8: Vec<u16>,
}

impl VisualWeights {
    /// Computes normalized Q8 spatial visual weights from visible luma `source`.
    /// Returns `None` when the frame is smaller than one XPSNR block.
    #[inline(never)]
    pub(super) fn new<T: ReconSample>(
        backend: Option<SimdBackend>,
        source: PlaneSlice<'_, T>,
        bit_depth: BitDepth,
    ) -> Option<Self> {
        let size = (source.width(), source.height());
        let (block, coarse) = grid_params(size)?;
        let sums = activity_sums(
            backend,
            source,
            [None, None],
            ActivityFilter {
                block,
                coarse,
                second_order: false,
            },
        );
        Self::from_sums(&sums, size, block, coarse, bit_depth)
    }

    #[inline(never)]
    fn from_sums(
        sums: &[[u64; 2]],
        (width, height): (usize, usize),
        block: usize,
        coarse: bool,
        bit_depth: BitDepth,
    ) -> Option<Self> {
        let samples = width * height;
        let reach = if coarse { 2 } else { 1 };
        let extent = |start: usize, end: usize| {
            let len = block.min(end - start);
            let first = usize::from(start == 0) * reach;
            let last = usize::from(start + len == end) * reach;
            (len as u64, len.saturating_sub(first + last) as u32)
        };
        let cols = width.div_ceil(block);
        let rows = height.div_ceil(block);
        let across: Vec<_> = (0..cols).map(|c| extent(c * block, width)).collect();
        let least = f64::from(i32::from(bit_depth.bits()) - 6).exp2();
        let mut cells = Vec::with_capacity(sums.len());
        for (r, row_sums) in sums.chunks(cols).enumerate() {
            let (down, inner_down) = extent(r * block, height);
            for (&[spatial, _], &(wide, inner_wide)) in row_sums.iter().zip(&across) {
                let filtered = inner_wide * inner_down;
                let activity = if filtered > 0 {
                    (spatial as f64 / f64::from(filtered)).max(least)
                } else {
                    least
                };
                cells.push((1.0 / activity, wide * down, spatial > 0));
            }
        }
        if samples <= MAX_LIMITED_SAMPLES {
            let mut above: &[(f64, u64, bool)] = &[];
            for row in cells.chunks_mut(cols) {
                let mut left = 0.0f64;
                for c in 0..row.len() {
                    let right = row.get(c + 1).map_or(0.0, |v| v.0);
                    let up = above.get(c).map_or(0.0, |v| v.0);
                    let limit = left.max(right).max(up);
                    if limit > 0.0 && limit < row[c].0 {
                        row[c].0 = limit;
                    }
                    left = row[c].0;
                }
                above = row;
            }
        }
        let (mut active_sum, mut active_area, mut all_sum, mut all_area) = (0.0, 0u64, 0.0, 0u64);
        for &(w, area, active) in &cells {
            let wa = w * area as f64;
            all_sum += wa;
            all_area += area;
            if active {
                active_sum += wa;
                active_area += area;
            }
        }
        let mean = if active_area > 0 {
            active_sum / active_area as f64
        } else {
            all_sum / all_area.max(1) as f64
        };
        if !mean.is_finite() || mean <= 0.0 {
            return None;
        }
        let mut weights_q8: Vec<u16> = cells
            .iter()
            .map(|&(w, ..)| {
                let scaled = (w / mean * f64::from(UNIT_WEIGHT_Q8)).round();
                (scaled as u32).clamp(u32::from(MIN_WEIGHT_Q8), u32::from(MAX_WEIGHT_Q8)) as u16
            })
            .collect();
        let (mut c_sum, mut c_area) = (0u128, 0u128);
        for (&w, &(_, area, active)) in weights_q8.iter().zip(&cells) {
            if active || active_area == 0 {
                c_sum += u128::from(w) * u128::from(area);
                c_area += u128::from(area);
            }
        }
        if c_sum > 0 && c_area > 0 {
            let target = c_area * u128::from(UNIT_WEIGHT_Q8);
            for w in &mut weights_q8 {
                let adj = (u128::from(*w) * target + (c_sum >> 1)) / c_sum;
                *w = adj.clamp(u128::from(MIN_WEIGHT_Q8), u128::from(MAX_WEIGHT_Q8)) as u16;
            }
        }
        Some(Self {
            width,
            height,
            block,
            cols,
            rows,
            weights_q8,
        })
    }

    /// Block-weighted SSE over a full visible plane using `sse_blocks`.
    #[inline(never)]
    pub(super) fn plane_sse<T: ReconSample>(
        &self,
        backend: Option<SimdBackend>,
        source: PlaneSlice<'_, T>,
        coded: PlaneSlice<'_, T>,
        (sub_x, sub_y): (u8, u8),
    ) -> u64 {
        let bw = (self.block >> sub_x).max(2);
        let bh = (self.block >> sub_y).max(1);
        let errors = sse_blocks(backend, source, coded, (bw, bh));
        self.weight_blocks(&errors)
    }

    #[inline(never)]
    fn weight_blocks(&self, errors: &[u64]) -> u64 {
        if errors.len() != self.weights_q8.len() {
            return errors.iter().copied().sum();
        }
        let weighted: u128 = errors
            .iter()
            .zip(&self.weights_q8)
            .map(|(&sse, &w)| u128::from(sse) * u128::from(w))
            .sum();
        ((weighted + 128) >> 8) as u64
    }

    /// Block-weighted SSE over the visible part of `(left, top, width, height)`
    /// in plane coordinates with chroma shift `(sub_x, sub_y)`.
    #[inline(never)]
    pub(super) fn region_sse(
        &self,
        (vis_w, vis_h): (usize, usize),
        (left, top, width, height): (usize, usize, usize, usize),
        (sub_x, sub_y): (u8, u8),
        sse_rect: &dyn Fn((usize, usize, usize, usize)) -> u64,
    ) -> u64 {
        let right = left.saturating_add(width).min(vis_w);
        let bottom = top.saturating_add(height).min(vis_h);
        if left >= right || top >= bottom {
            return 0;
        }
        let bw = (self.block >> sub_x).max(1);
        let bh = (self.block >> sub_y).max(1);
        let c0 = left / bw;
        let c1 = right.div_ceil(bw).min(self.cols);
        let r0 = top / bh;
        let r1 = bottom.div_ceil(bh).min(self.rows);
        let mut weighted = 0u128;
        for br in r0..r1 {
            let y0 = (br * bh).max(top);
            let y1 = ((br + 1) * bh).min(bottom);
            if y0 >= y1 {
                continue;
            }
            for bc in c0..c1 {
                let x0 = (bc * bw).max(left);
                let x1 = ((bc + 1) * bw).min(right);
                if x0 >= x1 {
                    continue;
                }
                let sse = sse_rect((x0, y0, x1 - x0, y1 - y0));
                weighted += u128::from(sse) * u128::from(self.weights_q8[br * self.cols + bc]);
            }
        }
        ((weighted + 128) >> 8) as u64
    }

    /// Area-weighted mean Q8 visual weight over luma rectangle
    /// `(left, top, width, height)`.
    #[inline(never)]
    pub(super) fn rect_weight_q8(
        &self,
        (left, top, width, height): (usize, usize, usize, usize),
    ) -> u32 {
        let right = left.saturating_add(width).min(self.width);
        let bottom = top.saturating_add(height).min(self.height);
        if left >= right || top >= bottom {
            return UNIT_WEIGHT_Q8;
        }
        let c0 = left / self.block;
        let c1 = right.div_ceil(self.block).min(self.cols);
        let r0 = top / self.block;
        let r1 = bottom.div_ceil(self.block).min(self.rows);
        let (mut sum, mut area) = (0u64, 0u64);
        for br in r0..r1 {
            let dy = ((br + 1) * self.block).min(bottom) - (br * self.block).max(top);
            for bc in c0..c1 {
                let dx = ((bc + 1) * self.block).min(right) - (bc * self.block).max(left);
                let pixels = (dx * dy) as u64;
                sum += u64::from(self.weights_q8[br * self.cols + bc]) * pixels;
                area += pixels;
            }
        }
        (sum + (area >> 1))
            .checked_div(area)
            .map_or(UNIT_WEIGHT_Q8, |v| v as u32)
    }
}

#[inline(never)]
fn grid_params((width, height): (usize, usize)) -> Option<(usize, bool)> {
    let samples = width * height;
    let block = 4 * (32.0 * (samples as f64 / UHD).sqrt() + 0.5) as usize;
    (block >= 4 && width >= 4 && height >= 4).then_some((block, samples > MAX_FINE_SAMPLES))
}

/// Scales an unsigned SSE value by a Q8 weight.
#[inline(never)]
pub(super) fn scale_u64_q8(sse: u64, weight_q8: u32) -> u64 {
    if weight_q8 == UNIT_WEIGHT_Q8 {
        return sse;
    }
    ((u128::from(sse) * u128::from(weight_q8) + 128) >> 8) as u64
}

/// Scales a signed SSE delta by a Q8 weight with symmetric rounding.
#[inline(never)]
pub(super) fn scale_i64_q8(delta: i64, weight_q8: u32) -> i64 {
    if weight_q8 == UNIT_WEIGHT_Q8 {
        return delta;
    }
    let prod = i128::from(delta) * i128::from(weight_q8);
    let rounded = if prod >= 0 {
        (prod + 128) >> 8
    } else {
        -((-prod + 128) >> 8)
    };
    i64::try_from(rounded).unwrap_or(if delta < 0 { i64::MIN } else { i64::MAX })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_filter::samples::plane_sse;
    use splot_recon::{Plane, PlaneRect, PlaneSize};

    #[test]
    fn visual_weights_favor_smooth_over_textured_and_match_across_bit_depths() {
        let (width, height) = (128usize, 128usize);
        let mut luma8 = vec![0u8; width * height];
        for y in 0..height {
            for x in 0..width {
                luma8[y * width + x] = if x < width / 2 {
                    96 + (x / 4 + y / 4) as u8
                } else if (x + y) % 2 == 0 {
                    220
                } else {
                    40
                };
            }
        }
        let luma10: Vec<u16> = luma8.iter().map(|&v| u16::from(v) << 2).collect();
        let slice8 = PlaneSlice::from_strided(&luma8, width, width, height).unwrap();
        let slice10 = PlaneSlice::from_strided(&luma10, width, width, height).unwrap();
        let backend = Some(crate::test_simd_backend());
        let w8 = VisualWeights::new(backend, slice8, BitDepth::Eight).unwrap();
        let w10 = VisualWeights::new(backend, slice10, BitDepth::Ten).unwrap();
        assert_eq!(w8.weights_q8, w10.weights_q8);
        assert!(
            w8.weights_q8
                .iter()
                .all(|&w| (MIN_WEIGHT_Q8..=MAX_WEIGHT_Q8).contains(&w))
        );
        let smooth = w8.rect_weight_q8((0, 0, 64, 128));
        let textured = w8.rect_weight_q8((64, 0, 64, 128));
        assert!(
            smooth > textured * 2,
            "smooth {smooth} should strongly exceed textured {textured}"
        );
        let coded8: Vec<u8> = luma8.iter().map(|&v| v.saturating_add(3)).collect();
        let plane = Plane::<u8>::from_vec(
            PlaneSize::new(width, height).unwrap(),
            width,
            PlaneRect::new(0, 0, width, height).unwrap(),
            coded8,
        )
        .unwrap();
        let full = w8.plane_sse(backend, slice8, plane.as_plane_ref(), (0, 0));
        let reg = w8.region_sse((width, height), (0, 0, width, height), (0, 0), &|r| {
            plane_sse(backend, slice8, &plane, r)
        });
        assert_eq!(full, reg);
    }
}
