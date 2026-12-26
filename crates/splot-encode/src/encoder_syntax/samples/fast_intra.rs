// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The costs of luma intra modes from the border of a block alone: no plan,
//! and the reconstruction stays as it is.

use splot_core::simd::SimdBackend;
use splot_decode::codec_shared::pipeline::general_intra::wide_angle_mapped_p_angle;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraCardinalDirection, IntraDcEdges, IntraDirectionalAngle,
    IntraDirectionalAngleEdges, IntraMiddleDirectionalAngle, IntraMiddleDirectionalAngleEdges,
    IntraPaethEdges, IntraRectBlockSize, IntraSmoothEdges, IntraSmoothMode, PlaneId, ReconSample,
    predict_intra_cardinal_directional_rect_into, predict_intra_dc_rect_value,
    predict_intra_directional_angle_rect_into_with,
    predict_intra_middle_directional_angle_rect_into_with, predict_intra_paeth_rect_into_with,
    predict_intra_smooth_rect_into_with,
};

use super::source::luma;
use super::{OUTSIDE, Result, TileSamples, dims, front, rule};
use crate::encoder_syntax::IntraMode;
use crate::kernels::{gradient_products, intra_costs, sad_with, satd_with};

/// A luma block whose whole border the reconstruction holds.
pub(crate) struct FastIntraBlock {
    /// The luma position, past the first row and column of the frame.
    pub(in crate::encoder_syntax) x: usize,
    pub(in crate::encoder_syntax) y: usize,
    pub(in crate::encoder_syntax) size: IntraRectBlockSize,
    /// The decoded samples to the right of the row above that it may read.
    pub(in crate::encoder_syntax) above_right: usize,
    /// The decoded samples below the column to the left that it may read.
    pub(in crate::encoder_syntax) below_left: usize,
}

/// The border samples of a [`FastIntraBlock`].
struct Edges<T> {
    size: IntraRectBlockSize,
    bit_depth: BitDepth,
    backend: SimdBackend,
    /// `above[0]` is `top_left`, `above[1..=w+h]` is above + extended above-right.
    above: [T; 129],
    /// `left[0]` is `top_left`, `left[1..=h+w]` is left + extended below-left.
    left: [T; 129],
}

impl<T: ReconSample> TileSamples<T> {
    /// The directional modes, the one along which the source of `block` changes
    /// least first. From the gradients at the positions of the block, one up and
    /// one to the left, the change along the angle `a` is `xx cos^2(a) + 2 xy
    /// cos(a) sin(a) + yy sin^2(a)`.
    pub(crate) fn rank_directions(&self, block: &FastIntraBlock) -> Result<[IntraMode; 8]> {
        const FACTORS_Q10: [(IntraMode, [i64; 3]); 8] = [
            (IntraMode::Vertical, [0, 0, 1024]),
            (IntraMode::Horizontal, [1024, 0, 0]),
            (IntraMode::D45, [512, 1024, 512]),
            (IntraMode::D135, [512, -1024, 512]),
            (IntraMode::D113, [156, -737, 868]),
            (IntraMode::D157, [868, -737, 156]),
            (IntraMode::D203, [868, 737, 156]),
            (IntraMode::D67, [156, 737, 868]),
        ];
        let size = (block.size.width(), block.size.height());
        let rect = (block.x - 2, block.y - 2, size.0 + 2, size.1 + 2);
        let [xx, xy, yy] =
            gradient_products(self.backend, luma(self.source.as_deref(), rect)?, size);
        let mut ranked = FACTORS_Q10.map(|(mode, [c, m, s])| (c * xx + m * xy + s * yy, mode));
        ranked.sort_by_key(|&(change, _)| change);
        Ok(ranked.map(|(_, mode)| mode))
    }

    /// The SAD, or else the SATD, of the source against the prediction of each
    /// of `modes` without an angle delta, at the value of the mode. One pass over
    /// the source costs the DC, vertical and horizontal modes of a list that
    /// starts with them.
    pub(crate) fn fast_intra_costs(
        &mut self,
        block: &FastIntraBlock,
        modes: &[IntraMode],
        sad: bool,
    ) -> Result<[u64; 13]> {
        let edges = Edges::read(&self.workspace, self.backend, block)?;
        let (w, h) = (block.size.width(), block.size.height());
        let (source, stride) = luma(self.source.as_deref(), (block.x, block.y, w, h))?;
        let size = dims((w, h))?;
        let mut costs = [0; 13];
        let first = [IntraMode::Dc, IntraMode::Vertical, IntraMode::Horizontal];
        let direct = if modes.starts_with(&first) { 3 } else { 0 };
        if direct > 0 {
            let (above, left) = edges.edges();
            let found = intra_costs(
                self.backend,
                (source, stride),
                above,
                left,
                edges.dc()?.to_u16(),
                sad,
            );
            costs[..direct].copy_from_slice(&found.map(u64::from));
        }
        for &mode in modes.iter().filter(|&&mode| mode as usize >= direct) {
            let prediction = front(&mut self.trial, w * h);
            edges.predict(mode, prediction)?;
            costs[mode as usize] = if sad {
                u64::from(sad_with(
                    Some(self.backend),
                    (source, stride),
                    (prediction, w),
                    size,
                ))
            } else {
                satd_with(Some(self.backend), (source, stride), (prediction, w), size)
            };
        }
        Ok(costs)
    }
}

impl<T: ReconSample> Edges<T> {
    /// The border of `block` in the reconstruction, repeated past its ends.
    fn read(
        workspace: &CurrentFrameWorkspace<T>,
        backend: SimdBackend,
        block: &FastIntraBlock,
    ) -> Result<Self> {
        let (w, h) = (block.size.width(), block.size.height());
        let plane = workspace
            .plane(PlaneId::Y)
            .map_err(rule("fast intra plane"))?;
        let (stored, stride) = (plane.storage_size(), plane.stride_samples());
        let top = 1 + w + block.above_right;
        if block.x - 1 + top > stored.width() || block.y + h + block.below_left > stored.height() {
            return Err(OUTSIDE);
        }
        let border = &plane.samples()[(block.y - 1) * stride + block.x - 1..];
        let (mut above, mut left) = ([T::default(); 129], [T::default(); 129]);
        above[..top].copy_from_slice(&border[..top]);
        above[top..=w + h].fill(border[top - 1]);
        let bottom = h + block.below_left;
        for (sample, row) in left[..=bottom].iter_mut().zip(border.chunks(stride)) {
            *sample = row[0];
        }
        let last = left[bottom];
        left[bottom + 1..=w + h].fill(last);
        Ok(Self {
            size: block.size,
            bit_depth: workspace.info().bit_depth(),
            backend,
            above,
            left,
        })
    }

    fn edges(&self) -> (&[T], &[T]) {
        (
            &self.above[1..=self.size.width()],
            &self.left[1..=self.size.height()],
        )
    }

    fn dc(&self) -> Result<T> {
        let (above, left) = self.edges();
        let edges = IntraDcEdges::new(Some(left), Some(above));
        predict_intra_dc_rect_value(self.backend, self.bit_depth, self.size, edges)
            .map_err(rule("fast intra dc"))
    }

    /// Writes the row-major prediction of `y_mode` without an angle delta.
    fn predict(&self, y_mode: IntraMode, out: &mut [T]) -> Result<()> {
        use IntraMode::{
            D45, D67, D113, D135, D157, D203, Dc, Horizontal, Paeth, Smooth, SmoothHorizontal,
            SmoothVertical, Vertical,
        };
        let (backend, depth, size) = (self.backend, self.bit_depth, self.size);
        let (above, left) = self.edges();
        let (w, h) = (above.len(), left.len());
        match y_mode {
            Dc => out.fill(self.dc()?),
            Vertical | Horizontal => {
                use IntraCardinalDirection as Dir;
                use IntraDirectionalAngleEdges as Edge;
                let (dir, edges, context) = if y_mode == Vertical {
                    (Dir::Vertical, Edge::above(above), "fast intra vertical")
                } else {
                    (Dir::Horizontal, Edge::left(left), "fast intra horizontal")
                };
                predict_intra_cardinal_directional_rect_into(
                    backend, depth, size, dir, edges, out, w,
                )
                .map_err(rule(context))?;
            }
            Paeth => {
                let backend = if w * h >= 1024 {
                    backend
                } else {
                    backend.without_avx512()
                };
                let edges = IntraPaethEdges::new(left, above, self.above[0]);
                predict_intra_paeth_rect_into_with(backend, depth, size, edges, out, w)
                    .map_err(rule("fast intra paeth"))?;
            }
            Smooth | SmoothVertical | SmoothHorizontal => {
                let mode = match y_mode {
                    Smooth => IntraSmoothMode::Smooth,
                    SmoothVertical => IntraSmoothMode::SmoothVertical,
                    _ => IntraSmoothMode::SmoothHorizontal,
                };
                let edges = IntraSmoothEdges::new(&self.left[1..=h + 1], &self.above[1..=w + 1]);
                predict_intra_smooth_rect_into_with(backend, depth, size, mode, edges, out, w)
                    .map_err(rule("fast intra smooth"))?;
            }
            D45 | D67 | D203 => {
                let nominal = match y_mode {
                    D45 => 45,
                    D67 => 67,
                    _ => 203,
                };
                let angle = wide_angle_mapped_p_angle(w, h, nominal);
                let angle = IntraDirectionalAngle::try_from_p_angle(angle.unsigned_abs() as u16)
                    .map_err(rule("fast intra angle"))?;
                let edges = if angle.uses_above_edge() {
                    IntraDirectionalAngleEdges::above(&self.above[1..=w + h])
                } else {
                    IntraDirectionalAngleEdges::left(&self.left[1..=h + w])
                };
                predict_intra_directional_angle_rect_into_with(
                    backend, depth, size, angle, edges, out, w,
                )
                .map_err(rule("fast intra angle"))?;
            }
            D113 | D135 | D157 => {
                let angle = match y_mode {
                    D113 => IntraMiddleDirectionalAngle::D113,
                    D135 => IntraMiddleDirectionalAngle::D135,
                    _ => IntraMiddleDirectionalAngle::D157,
                };
                let edges =
                    IntraMiddleDirectionalAngleEdges::both(&self.left[..=h], &self.above[..=w]);
                predict_intra_middle_directional_angle_rect_into_with(
                    backend, depth, size, angle, edges, out, w,
                )
                .map_err(rule("fast intra middle"))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::Samples;
    use crate::tile_writer::INTRA_MODES;

    /// The one pass over the source for the first three modes of a list costs
    /// the same as the prediction of each mode.
    #[test]
    fn a_list_costs_the_same_as_its_modes() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            check_modes(bit_depth);
        }
    }

    fn check_modes(bit_depth: BitDepth) {
        let values = usize::from(bit_depth.max_sample()) - 2;
        let noise = |step: usize| -> Vec<u16> {
            let samples = (0..64 * 64).map(|i| (i * i * step % values) as u16);
            samples.collect()
        };
        let (source, frame) = (noise(1), noise(3));
        let mut tile = Samples::with_luma(&source, 64, bit_depth);
        tile.write_plane(PlaneId::Y, &frame);
        for (log2_w, log2_h, above_right, below_left) in
            [(2, 2, 4, 0), (3, 4, 8, 8), (5, 3, 0, 32), (4, 5, 16, 0)]
        {
            let size = IntraRectBlockSize::new(log2_w, log2_h).unwrap();
            let (x, y) = (8, 16);
            let block = FastIntraBlock {
                x,
                y,
                size,
                above_right,
                below_left,
            };
            for sad in [false, true] {
                let list = tile.fast_intra_costs(&block, &INTRA_MODES, sad).unwrap();
                for mode in INTRA_MODES {
                    let single = tile.fast_intra_costs(&block, &[mode], sad).unwrap();
                    assert_eq!(list[mode as usize], single[mode as usize], "{mode:?} {sad}");
                }
            }
            let vertical: u64 = (0..size.height())
                .flat_map(|dy| (0..size.width()).map(move |dx| (y + dy) * 64 + x + dx))
                .map(|at| u64::from(source[at].abs_diff(frame[(y - 1) * 64 + at % 64])))
                .sum();
            let costs = tile.fast_intra_costs(&block, &[IntraMode::Vertical], true);
            assert_eq!(costs.unwrap()[IntraMode::Vertical as usize], vertical);
        }
    }

    /// On stripes along each angle, the first direction of the ranking is the
    /// one whose prediction costs least.
    #[test]
    fn stripes_rank_their_own_direction_first() {
        const SIN_COS_Q10: [(IntraMode, i64, i64); 8] = [
            (IntraMode::Vertical, 1024, 0),
            (IntraMode::Horizontal, 0, -1024),
            (IntraMode::D45, 724, 724),
            (IntraMode::D135, 724, -724),
            (IntraMode::D113, 943, -400),
            (IntraMode::D157, 400, -943),
            (IntraMode::D203, -400, -943),
            (IntraMode::D67, 943, 400),
        ];
        const PERIOD: i64 = 12 << 10;
        for (stripes, sin, cos) in SIN_COS_Q10 {
            let sample = |at: i64| {
                let across = (at % 64 * sin + at / 64 * cos).rem_euclid(PERIOD);
                (across.min(PERIOD - across) / 32) as u16
            };
            let source: Vec<_> = (0..64 * 64).map(sample).collect();
            let mut tile = Samples::with_luma(&source, 64, BitDepth::Eight);
            tile.write_plane(PlaneId::Y, &source);
            for (log2_w, log2_h) in [(2, 2), (3, 3), (4, 3), (3, 4), (4, 4)] {
                let size = IntraRectBlockSize::new(log2_w, log2_h).unwrap();
                let block = FastIntraBlock {
                    x: 16,
                    y: 16,
                    size,
                    above_right: size.height(),
                    below_left: size.width(),
                };
                let ranked = tile.rank_directions(&block).unwrap();
                let costs = tile.fast_intra_costs(&block, &ranked, true).unwrap();
                let least = ranked.iter().min_by_key(|&&mode| costs[mode as usize]);
                assert_eq!(ranked[0], stripes, "{log2_w} {log2_h}");
                assert_eq!(least, Some(&stripes), "{log2_w} {log2_h}");
            }
        }
    }
}
