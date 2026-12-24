// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The costs of luma intra modes from the border of a block alone: no plan,
//! and the reconstruction stays as it is.

use splot_core::simd::SimdBackend;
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
use crate::kernels::{intra_costs, kernels};

/// A luma block whose whole border the reconstruction holds.
pub(crate) struct FastIntraBlock {
    /// The luma position, past the first row and column of the frame.
    pub(in crate::encoder_syntax) x: usize,
    pub(in crate::encoder_syntax) y: usize,
    pub(in crate::encoder_syntax) size: IntraRectBlockSize,
    /// The samples above and to the right of the block that it may read.
    pub(in crate::encoder_syntax) above_right: usize,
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
    /// The SAD, or else the SATD, of the source against the prediction of each
    /// of `modes` without an angle delta, at the value of the mode. For more
    /// than 2 modes, one pass over the source costs the DC, vertical and
    /// horizontal modes, which every such list has.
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
        let direct = if modes.len() > 2 { 3 } else { 0 };
        if direct > 0 {
            let (above, left) = edges.edges();
            let found = intra_costs((source, stride), above, left, edges.dc()?.to_u16(), sad);
            costs[..direct].copy_from_slice(&found.map(u64::from));
        }
        for &mode in modes.iter().filter(|&&mode| mode as usize >= direct) {
            let prediction = front(&mut self.trial, w * h);
            edges.predict(mode, prediction)?;
            costs[mode as usize] = if sad {
                u64::from(kernels().sad(source, stride, prediction, w, size))
            } else {
                kernels().satd(source, stride, prediction, w, size)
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
        if block.x - 1 + top > stored.width() || block.y + h > stored.height() {
            return Err(OUTSIDE);
        }
        let border = &plane.samples()[(block.y - 1) * stride + block.x - 1..];
        let (mut above, mut left) = ([T::default(); 129], [T::default(); 129]);
        above[..top].copy_from_slice(&border[..top]);
        above[top..=w + h].fill(border[top - 1]);
        for (sample, row) in left[..=h].iter_mut().zip(border.chunks(stride)) {
            *sample = row[0];
        }
        let last = left[h];
        left[h + 1..=w + h].fill(last);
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
                let angle = match y_mode {
                    D45 => IntraDirectionalAngle::D45,
                    D67 => IntraDirectionalAngle::D67,
                    _ => IntraDirectionalAngle::D203,
                };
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
        for (log2_w, log2_h, above_right) in [(2, 2, 4), (3, 4, 8), (5, 3, 0), (4, 5, 16)] {
            let size = IntraRectBlockSize::new(log2_w, log2_h).unwrap();
            let (x, y) = (8, 16);
            let block = FastIntraBlock {
                x,
                y,
                size,
                above_right,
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
}
