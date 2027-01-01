// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The costs of luma intra modes from the border of a block alone: no plan,
//! and the reconstruction stays as it is.

use splot_core::simd::SimdBackend;
use splot_decode::codec_shared::pipeline::general_intra::wide_angle_mapped_p_angle;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraCardinalDirection, IntraDcEdges, IntraDipEdges,
    IntraDirectionalAngle, IntraDirectionalAngleEdges, IntraMiddleDirectionalAngle,
    IntraMiddleDirectionalAngleEdges, IntraPaethEdges, IntraRectBlockSize, IntraSmoothEdges,
    IntraSmoothMode, PlaneId, ReconSample, predict_intra_cardinal_directional_rect_into,
    predict_intra_dc_rect_value, predict_intra_dip_rect_into_with,
    predict_intra_directional_angle_rect_into_with, predict_intra_ibp_dc_rect_into_with,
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
    /// Whether `enable_ibp` applies to `Dc` and angular modes.
    pub(crate) enable_ibp: bool,
}

/// The border samples of a [`FastIntraBlock`].
struct Edges<T> {
    size: IntraRectBlockSize,
    bit_depth: BitDepth,
    backend: SimdBackend,
    enable_ibp: bool,
    /// `above[0]` is `top_left`, `above[1..=w+h]` is above + extended above-right.
    above: [T; 129],
    /// `left[0]` is `top_left`, `left[1..=h+w]` is left + extended below-left.
    left: [T; 129],
}

/// A directional luma mode and its angle delta, by its place in the order of
/// the angles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Direction(u8);

impl Direction {
    const MODES: [IntraMode; 8] = [
        IntraMode::D45,
        IntraMode::D67,
        IntraMode::Vertical,
        IntraMode::D113,
        IntraMode::D135,
        IntraMode::D157,
        IntraMode::Horizontal,
        IntraMode::D203,
    ];

    /// The cosine and the sine of twice each angle.
    #[rustfmt::skip]
    const DOUBLE_ANGLE_Q10: [(i16, i16); 56] = [
        (316, 974), (213, 1002), (107, 1018), (0, 1024), (-107, 1018), (-213, 1002), (-316, 974),
        (-449, 920), (-543, 868), (-630, 807), (-711, 737), (-784, 658), (-849, 573), (-904, 481),
        (-974, 316), (-1002, 213), (-1018, 107), (-1024, 0), (-1018, -107), (-1002, -213), (-974, -316),
        (-904, -481), (-849, -573), (-784, -658), (-711, -737), (-630, -807), (-543, -868), (-449, -920),
        (-316, -974), (-213, -1002), (-107, -1018), (0, -1024), (107, -1018), (213, -1002), (316, -974),
        (449, -920), (543, -868), (630, -807), (711, -737), (784, -658), (849, -573), (904, -481),
        (974, -316), (1002, -213), (1018, -107), (1024, 0), (1018, 107), (1002, 213), (974, 316),
        (904, 481), (849, 573), (784, 658), (711, 737), (630, 807), (543, 868), (449, 920),
    ];

    /// The `0..56` index of this direction.
    #[inline]
    pub(crate) const fn index(self) -> u8 {
        self.0
    }

    /// The direction of `mode` without an angle delta, `None` for a mode without
    /// a direction.
    pub(crate) fn of(mode: IntraMode) -> Option<Self> {
        let place = Self::MODES.iter().position(|&other| other == mode)?;
        u8::try_from(7 * place + 3).ok().map(Self)
    }

    /// The mode and its angle delta.
    pub(crate) fn mode(self) -> (IntraMode, i8) {
        let delta = (self.0 % 7).cast_signed() - 3;
        (Self::MODES[usize::from(self.0 / 7)], delta)
    }

    /// The next direction on `side`, `-1` or `1`, wrapping `0 <-> 55` when `wrap`.
    #[inline]
    pub(crate) fn next_wrapped(self, side: i8, wrap: bool) -> Option<Self> {
        if wrap {
            let wrapped = (i16::from(self.0) + i16::from(side)).rem_euclid(56) as u8;
            return Some(Self(wrapped));
        }
        let index = self.0.checked_add_signed(side)?;
        (index < 56).then_some(Self(index))
    }

    /// The § 7.13.2.8 mapped `p_angle` for a block of width `w` and height `h`.
    pub(crate) fn p_angle(self, w: usize, h: usize) -> i32 {
        const NOMINAL: [i32; 8] = [45, 67, 90, 113, 135, 157, 180, 203];
        let nominal = NOMINAL[usize::from(self.0 / 7)];
        let (_, delta) = self.mode();
        wide_angle_mapped_p_angle(w, h, nominal + 3 * i32::from(delta))
    }
}

/// The directions of the source of a block.
pub(crate) struct SourceDirections {
    /// The directional modes without an angle delta, the least change first.
    pub(crate) plain: [IntraMode; 8],
    /// The direction of the least change.
    pub(crate) exact: Direction,
}

impl<T: ReconSample> TileSamples<T> {
    /// The directions along which the source of `block` changes least. From the
    /// gradients at the positions of the block, one up and one to the left, twice
    /// the change along the angle `a` is `(xx - yy) cos(2a) + 2 xy sin(2a)` and a
    /// part that is the same for each angle. `None` if it is the same along all
    /// of them, as in a flat block.
    pub(crate) fn rank_directions(
        &self,
        block: &FastIntraBlock,
    ) -> Result<Option<SourceDirections>> {
        let size = (block.size.width(), block.size.height());
        let rect = (block.x - 2, block.y - 2, size.0 + 2, size.1 + 2);
        let [xx, xy, yy] =
            gradient_products(self.backend, luma(self.source.as_deref(), rect)?, size);
        if xx == yy && xy == 0 {
            return Ok(None);
        }
        let change = |direction: Direction| {
            let (cos, sin) = Direction::DOUBLE_ANGLE_Q10[usize::from(direction.0)];
            (xx - yy) * i64::from(cos) + 2 * xy * i64::from(sin)
        };
        let mut plain = Direction::MODES;
        crate::sort_small_by_key(&mut plain, |&mode| Direction::of(mode).map(change));
        let exact = (0..56)
            .map(Direction)
            .min_by_key(|&direction| change(direction));
        Ok(exact.map(|exact| SourceDirections { plain, exact }))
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
            if block.enable_ibp && (w != 4 || h != 4) {
                let prediction = front(&mut self.trial, w * h);
                edges.predict(IntraMode::Dc, prediction)?;
                costs[0] = if sad {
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
    /// Reads the border once and scores all 12 `(dip_mode, dip_transpose)` pairs
    /// via `predict_intra_dip_rect_into_with` + SATD.
    #[inline(never)]
    pub(crate) fn fast_dip_scores(
        &mut self,
        block: &FastIntraBlock,
    ) -> Result<[(u8, bool, u64); 12]> {
        let edges = Edges::read(&self.workspace, self.backend, block)?;
        let (w, h) = (block.size.width(), block.size.height());
        let (source, stride) = luma(self.source.as_deref(), (block.x, block.y, w, h))?;
        let size = dims((w, h))?;
        let above_len = (w + block.above_right).min(w + (w >> 2));
        let left_len = (h + block.below_left).min(h + (h >> 2));
        let dip_edges = IntraDipEdges::new(
            &edges.left[1..=left_len],
            &edges.above[1..=above_len],
            edges.above[0],
        );
        let mut out = [(0u8, false, u64::MAX); 12];
        let mut idx = 0usize;
        for mode in 0..6u8 {
            for transpose in [false, true] {
                let prediction = front(&mut self.trial, w * h);
                predict_intra_dip_rect_into_with(
                    self.backend,
                    edges.bit_depth,
                    block.size,
                    usize::from(mode),
                    transpose,
                    dip_edges,
                    prediction,
                    w,
                )
                .map_err(rule("fast intra dip"))?;
                let satd = satd_with(Some(self.backend), (source, stride), (prediction, w), size);
                out[idx] = (mode, transpose, satd);
                idx += 1;
            }
        }
        Ok(out)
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
        let above_end = (w + h).max(w + block.above_right).min(128);
        above[..top].copy_from_slice(&border[..top]);
        if top <= above_end {
            above[top..=above_end].fill(border[top - 1]);
        }
        let bottom = h + block.below_left;
        left[0] = above[0];
        crate::kernels::read_column(&border[stride..], stride, &mut left[1..=bottom]);
        let last = left[bottom];
        let left_end = (w + h).max(h + block.below_left).min(128);
        if bottom < left_end {
            left[bottom + 1..=left_end].fill(last);
        }
        Ok(Self {
            size: block.size,
            bit_depth: workspace.info().bit_depth(),
            backend,
            enable_ibp: block.enable_ibp,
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
            Dc => {
                if self.enable_ibp && (w != 4 || h != 4) {
                    let edges = IntraDcEdges::new(Some(left), Some(above));
                    predict_intra_ibp_dc_rect_into_with(backend, depth, size, edges, out, w)
                        .map_err(rule("fast intra ibp dc"))?;
                } else {
                    out.fill(self.dc()?);
                }
            }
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
        for enable_ibp in [false, true] {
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
                    enable_ibp,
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

    /// On stripes along each angle, the exact direction is that angle or one next
    /// to it, and the first plain mode has the least cost of its kind. A flat
    /// block has no direction.
    #[test]
    fn stripes_rank_their_own_direction_first() {
        let block = |log2_w, log2_h| {
            let size = IntraRectBlockSize::new(log2_w, log2_h).unwrap();
            FastIntraBlock {
                x: 16,
                y: 16,
                size,
                above_right: size.height(),
                below_left: size.width(),
                enable_ibp: false,
            }
        };
        let flat = Samples::with_luma(&[77; 64 * 64], 64, BitDepth::Eight);
        assert!(flat.rank_directions(&block(3, 3)).unwrap().is_none());
        for index in 0..56 {
            let direction = Direction(index);
            let (stripes, angle_delta) = direction.mode();
            let angle = f64::from(45 + 3 * i32::from(angle_delta))
                + [0.0, 22.0, 45.0, 68.0, 90.0, 112.0, 135.0, 158.0][usize::from(index / 7)];
            let (sin, cos) = (2.0 * angle).to_radians().sin_cos();
            let entry = [cos, sin].map(|value| (1024.0 * value).round() as i16);
            assert_eq!(
                <[i16; 2]>::from(Direction::DOUBLE_ANGLE_Q10[usize::from(index)]),
                entry
            );
            let source = crate::test_support::stripes(stripes, angle_delta);
            let mut tile = Samples::with_luma(&source, 64, BitDepth::Eight);
            tile.write_plane(PlaneId::Y, &source);
            for (log2_w, log2_h) in [(2, 2), (3, 3), (4, 3), (3, 4), (4, 4)] {
                let block = block(log2_w, log2_h);
                let ranked = tile.rank_directions(&block).unwrap().unwrap();
                let exact = ranked.exact.0;
                assert!(
                    exact.abs_diff(index) <= 1,
                    "{exact} {index} {log2_w} {log2_h}"
                );
                if angle_delta == 0 {
                    let costs = tile.fast_intra_costs(&block, &ranked.plain, true).unwrap();
                    let least = ranked
                        .plain
                        .iter()
                        .min_by_key(|&&mode| costs[mode as usize]);
                    assert_eq!(ranked.plain[0], stripes, "{log2_w} {log2_h}");
                    assert_eq!(least, Some(&stripes), "{log2_w} {log2_h}");
                }
            }
        }
    }

    #[test]
    fn fast_dip_scores_and_waip_wraparound() {
        assert_eq!(Direction(0).next_wrapped(-1, false), None);
        assert_eq!(Direction(55).next_wrapped(1, false), None);
        assert_eq!(Direction(0).next_wrapped(-1, true), Some(Direction(55)));
        assert_eq!(Direction(55).next_wrapped(1, true), Some(Direction(0)));
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let max = usize::from(bit_depth.max_sample());
            let noise = |k: usize| -> Vec<u16> {
                (0..128 * 64)
                    .map(|i| ((i * 73 + k * 19 + (i >> 6) * 37) % (max + 1)) as u16)
                    .collect()
            };
            let (source, frame) = (noise(1), noise(5));
            let mut tile = Samples::with_luma(&source, 128, bit_depth);
            tile.write_plane(PlaneId::Y, &frame);
            for (log2_w, log2_h, ar, bl) in [(3, 4, 4, 8), (4, 3, 8, 4), (6, 3, 16, 16)] {
                let size = IntraRectBlockSize::new(log2_w, log2_h).unwrap();
                let (w, h) = (size.width(), size.height());
                let block = FastIntraBlock {
                    x: 16,
                    y: 16,
                    size,
                    above_right: ar,
                    below_left: bl,
                    enable_ibp: true,
                };
                let scores = tile.fast_dip_scores(&block).unwrap();
                let mut pred = vec![0u16; w * h];
                let above_len = (w + ar).min(w + (w >> 2));
                let left_len = (h + bl).min(h + (h >> 2));
                let above = &frame[15 * 128 + 16..15 * 128 + 16 + above_len];
                let left: Vec<u16> = (0..left_len)
                    .map(|dy| frame[(16 + dy) * 128 + 15])
                    .collect();
                let top_left = frame[15 * 128 + 15];
                let edges = IntraDipEdges::new(&left, above, top_left);
                for &(mode, transpose, satd) in &scores {
                    predict_intra_dip_rect_into_with(
                        tile.backend(),
                        bit_depth,
                        size,
                        usize::from(mode),
                        transpose,
                        edges,
                        &mut pred,
                        w,
                    )
                    .unwrap();
                    let expected = satd_with(
                        Some(tile.backend()),
                        (&source[16 * 128 + 16..], 128),
                        (&pred, w),
                        dims((w, h)).unwrap(),
                    );
                    assert_eq!(
                        satd, expected,
                        "{bit_depth:?} {w}x{h} dip({mode}, {transpose})"
                    );
                }
            }
        }
    }
}
