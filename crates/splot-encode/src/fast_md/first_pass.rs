// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The first partition pass, from one transform per block: the squares of camera
//! content here, the blocks of a screen key frame in [`super::screen_tree`].
//!
//! A sum of absolute differences does not see what a large transform saves on
//! a smooth residual, so it splits moving flat areas too much.

use core::array::from_fn;

use splot_recon::{InverseTransform1dType, InverseTransform2dDim};

use super::partition::FastSplitMask;
use super::*;
use crate::frame::{ByDepth, by_depth};
use crate::kernels::{BlockDims, ForwardTransform2d, Quantizer, limited_energy};
use crate::motion_search::SearchSamples;
use crate::palette::PaletteSearch;

/// The price of a coded coefficient in 1/256 bit: 1200 of rate and 185 of
/// distortion.
///
/// The rate is the slope of a weighted least-squares line through 10001 final
/// luma blocks of this encoder (two clips, four quantizers). The slope of each
/// transform size alone is between 1181 and 1223. The distortion is that of a
/// uniform quantizer, `q^2 / 12`, over `lambda = 0.1155 * q^2` per bit.
pub(super) const LEVEL_COST: u64 = 1385;
/// The distortion in [`LEVEL_COST`].
pub(super) const LEVEL_DISTORTION: f32 = 185.0;

/// A square tries its quadrants when it costs more than this many leaves
/// without a residual. At 4 the bound is exact, because four quadrants cost at
/// least four leaves. At 16 preset 10 does 3% less work for 0.3% more bits.
const SPLIT_FLOOR: u64 = 16;

pub(super) const MAX_SIDE: usize = 64;

/// The transforms and the buffers of the pass, reused across the superblocks of
/// a tile.
pub(crate) struct FirstPass {
    /// The DCTs by log2 height and log2 width, from 4 to 64 samples; those of
    /// the rectangles only for a screen key frame.
    transforms: [[Option<ForwardTransform2d>; 5]; 5],
    pub(super) residual: Vec<i32>,
    coeffs: Vec<i32>,
    scratch: Vec<i32>,
    predictions: Vec<u16>,
    pub(super) palette: PaletteSearch,
}

/// What the blocks of one superblock share.
pub(super) struct Pass<'a> {
    /// The luma samples, padded by a superblock on the right and below, and
    /// their stride.
    pub(super) source: (&'a [u16], usize),
    pub(super) frame: (usize, usize),
    motion: Option<&'a MotionSearch>,
    pub(super) lambda: Lambda,
    /// The cost of a leaf without a residual, in 1/256 bit.
    leaf_cost: u64,
    pub(super) min_side: usize,
    pub(super) max_side: usize,
    /// The DC prediction of a square without neighbours.
    mid_sample: u16,
    pub(super) buffers: &'a mut FirstPass,
    mask: FastSplitMask,
}

impl FirstPass {
    pub(crate) fn new(bit_depth: BitDepth, rectangles: bool) -> Self {
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        let transform = |log2_h: usize, log2_w: usize| {
            let (w, h) = (log2_w as u32 + 2, log2_h as u32 + 2);
            (rectangles || w == h)
                .then(|| ForwardTransform2d::new(w, h, dct, dct, bit_depth).ok())
                .flatten()
        };
        let area = MAX_SIDE * MAX_SIDE;
        Self {
            transforms: from_fn(|log2_h| from_fn(|log2_w| transform(log2_h, log2_w))),
            residual: vec![0; area],
            coeffs: vec![0; area / 4],
            scratch: Vec::new(),
            predictions: vec![0; 3 * area],
            palette: PaletteSearch::default(),
        }
    }

    /// The split mask of the superblock `(left, top, side)`: a square splits
    /// when its four quadrants cost less.
    pub(super) fn split_mask(
        &mut self,
        syntax: &IntraTileSyntax,
        coder: &SourceResidualCoder<'_>,
        motion: Option<&MotionSearch>,
        (left, top, side): (usize, usize, usize),
        (preset, context): (&PresetParams, PresetContext),
    ) -> core::result::Result<FastSplitMask, TileWriterError> {
        let mut pass = Pass::new(self, syntax, coder, (preset, context));
        (pass.motion, pass.mask) = (motion, FastSplitMask::new(left, top));
        pass.min_side = pass.min_side.max(8);
        let quarter = side.min(MAX_SIDE);
        for y in (top..top + side).step_by(quarter) {
            for x in (left..left + side).step_by(quarter) {
                pass.square((x, y, quarter))?;
                if quarter < side && pass.mask.should_split(x, y, quarter) {
                    pass.mask.set_split(left, top, side);
                }
            }
        }
        Ok(pass.mask)
    }
}

impl<'a> Pass<'a> {
    pub(super) fn new(
        buffers: &'a mut FirstPass,
        syntax: &IntraTileSyntax,
        coder: &SourceResidualCoder<'a>,
        (preset, context): (&PresetParams, PresetContext),
    ) -> Self {
        let (rows4, cols4) = syntax.mi_dimensions();
        let (luma, stride, ..) = coder.source.luma();
        Self {
            source: (luma, stride),
            frame: (cols4 * 4, rows4 * 4),
            motion: None,
            lambda: coder.lambda,
            leaf_cost: u64::from(preset.pd0_leaf_bits) << 8,
            min_side: (1 << preset.min_block_log2.at(context)).min(MAX_SIDE),
            max_side: 1 << preset.max_block_log2,
            mid_sample: 1 << (coder.bit_depth.bits() - 1),
            buffers,
            mask: FastSplitMask::new(0, 0),
        }
    }

    /// The cost of the best quadtree of `(x, y, s)` in 1/256 bit; marks the
    /// squares that split.
    fn square(
        &mut self,
        (x, y, s): (usize, usize, usize),
    ) -> core::result::Result<u64, TileWriterError> {
        if x >= self.frame.0 || y >= self.frame.1 {
            return Ok(0);
        }
        let lambda = self.lambda;
        let leaf = if s <= self.max_side {
            let price = |coeffs: &[i32], size| coefficient_cost(coeffs, lambda, size);
            let open_loop = self
                .motion
                .and_then(|motion| motion.open_loop_prediction((x, y, s, s)));
            self.leaf_cost + self.residual_cost((x, y, s, s), open_loop, price)? as u64
        } else {
            u64::MAX
        };
        if s <= self.min_side || leaf <= SPLIT_FLOOR * self.leaf_cost {
            return Ok(leaf);
        }
        let half = s / 2;
        let mut split = 0u64;
        for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
            split = split.saturating_add(self.square((x + dx, y + dy, half))?);
            if split >= leaf {
                return Ok(leaf);
            }
        }
        self.mask.set_split(x, y, s);
        Ok(split)
    }

    /// `D / lambda + R` of the residual of `(x, y, w, h)` coded with one
    /// transform, in 1/256 bit. `prediction` is the block and its stride; without
    /// one, the pass predicts from the source samples around the block. `price`
    /// gives the cost of the coefficients of a `2^log2_w x 2^log2_h` block and of
    /// all their energy. The coefficients that a 64-point transform drops cost
    /// their energy.
    pub(super) fn residual_cost(
        &mut self,
        (x, y, w, h): (usize, usize, usize, usize),
        prediction: Option<SearchSamples<'_>>,
        price: impl Fn(&[i32], (u32, u32)) -> [f32; 2],
    ) -> core::result::Result<f32, TileWriterError> {
        let dims = BlockDims::new(w, h).map_err(kernel)?;
        let (luma, stride) = self.source;
        let source = &luma[y * stride + x..];
        let FirstPass {
            transforms,
            residual,
            coeffs,
            scratch,
            predictions,
            ..
        } = &mut *self.buffers;
        let mut sad = u32::MAX;
        let prediction = prediction.unwrap_or_else(|| {
            let samples = (luma, stride, self.mid_sample);
            let prediction;
            (sad, prediction) = predict_from_source(samples, (x, y, w, h), dims, predictions);
            ByDepth::Ten((prediction, w))
        });
        if sad == 0 {
            return Ok(0.0);
        }
        let (log2_w, log2_h) = (w.ilog2(), h.ilog2());
        let transform = transforms[log2_h as usize - 2][log2_w as usize - 2]
            .as_ref()
            .ok_or(TileWriterError::Shape("first pass block"))?;
        let residual = &mut residual[..w * h];
        by_depth!(prediction, (prediction, pred_stride) => {
            kernels().residual(source, stride, prediction, pred_stride, dims, residual);
        });
        let coeffs = &mut coeffs[..transform.coeff_width() * transform.coeff_height()];
        transform
            .forward_fast_dct_in(residual, coeffs, Some(scratch))
            .map_err(kernel)?;

        let [mut cost, coded] = price(coeffs, (log2_w, log2_h));
        if w.max(h) == MAX_SIDE {
            let sse = by_depth!(prediction, (prediction, pred_stride) => {
                kernels().sse(source, stride, prediction, pred_stride, dims)
            });
            cost += (sse as f32 * sample_unit(self.lambda) - coded).max(0.0);
        }
        Ok(cost)
    }
}

/// The cost of the DCT or ADST coefficients of a `2^log2_w x 2^log2_h` block in
/// 1/256 bit, when each costs its energy or [`LEVEL_COST`], whichever is lower,
/// and the cost of all their energy.
pub(super) fn coefficient_cost(coeffs: &[i32], lambda: Lambda, size: (u32, u32)) -> [f32; 2] {
    let in_bits = coefficient_unit(lambda, size);
    limited_energy(coeffs, LEVEL_COST as f32 / in_bits).map(|energy| energy * in_bits)
}

/// The cost of one unit of squared sample error in 1/256 bit.
pub(super) fn sample_unit(lambda: Lambda) -> f32 {
    16_777_216.0 / lambda.sse_per_bit_q16().max(1) as f32
}

/// The cost of one unit of coefficient energy of a `2^log2_w x 2^log2_h` block
/// in 1/256 bit.
pub(super) fn coefficient_unit(lambda: Lambda, (log2_w, log2_h): (u32, u32)) -> f32 {
    let dq_denom = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
    65536.0 / lambda.coefficient_q8(dq_denom).max(1) as f32
}

/// The best of the DC, vertical, and horizontal predictions of `(x, y, w, h)`
/// from the source samples around it, in rows of `w` samples, after its SAD.
fn predict_from_source<'a>(
    (luma, stride, mid_sample): (&[u16], usize, u16),
    (x, y, w, h): (usize, usize, usize, usize),
    dims: BlockDims,
    predictions: &'a mut [u16],
) -> (u32, &'a [u16]) {
    let above = (y > 0).then(|| &luma[(y - 1) * stride + x..][..w]);
    let left = |row: usize| luma[(y + row) * stride + x - 1];
    let edges = [
        above.map(|above| above.iter().copied().map(u32::from).sum::<u32>()),
        (x > 0).then(|| (0..h).map(|row| u32::from(left(row))).sum()),
    ];
    let count = (if y > 0 { w } else { 0 } + if x > 0 { h } else { 0 }) as u32;
    let dc = (edges.iter().flatten().sum::<u32>() + count / 2)
        .checked_div(count)
        .map_or(mid_sample, |dc| dc as u16);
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
    (best.0, &predictions[best.1 * w * h..][..w * h])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gop::{frame_tools, plan};
    use crate::headers::FrameFilterParams;
    use crate::intra_frame::{IntraFrameCoder, PaddedSource};
    use crate::kernels::motion::Motion;
    use crate::preset::PRESETS;
    use crate::{Config, Preset, SourceFrame};

    const SIDE: usize = 64;
    /// The frame is wider than the superblock, so that vectors stay inside it.
    const WIDTH: usize = 2 * SIDE;

    /// The squares of the first superblock that split, as `(x, y, side)`, in a
    /// frame of `luma` after a frame of `reference`, with the full-sample vector `vector(x)` in
    /// the lookahead cell that starts at column `x`.
    fn splits(
        reference: impl Fn(usize, usize) -> u16,
        luma: impl Fn(usize, usize) -> u16,
        vector: impl Fn(usize) -> i16,
    ) -> Vec<(usize, usize, usize)> {
        let mut config = Config::new(WIDTH as u32, SIDE as u32);
        config.preset = Preset::new(10).unwrap();
        let frame = |pts, luma: &dyn Fn(usize, usize) -> u16| {
            let samples = (0..WIDTH * SIDE).map(|i| luma(i % WIDTH, i / WIDTH));
            let chroma = vec![128; WIDTH * SIDE / 4];
            SourceFrame::new(&config, pts, [samples.collect(), chroma.clone(), chroma]).unwrap()
        };
        let mut coder = IntraFrameCoder::new(&config).unwrap();
        coder
            .encode_frame(&frame(0, &reference), &plan(0, config.keyint), 20)
            .unwrap();
        let presets = (&PRESETS[10], PresetContext::default());
        let core = plan(1, config.keyint)
            .header(
                &coder.sequence,
                &coder.state.references,
                120,
                &FrameFilterParams::default(),
                frame_tools(presets, &coder.tiles, 120),
            )
            .unwrap();
        let writer =
            KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
        let padded = PaddedSource::new(&frame(1, &luma), config.chroma, WIDTH, SIDE);
        let lambda = Lambda::from_qindex(120, config.bit_depth).unwrap();
        let field = Arc::new(FrameMotion::from_fn((2, 1), |size, col, _| Motion {
            sad: 0,
            mv: [vector(col * (8 << size)), 0],
        }));
        let motion =
            MotionSearch::new(writer.syntax(), &padded, presets, lambda, vec![Some(field)])
                .unwrap()
                .unwrap();
        let residual = SourceResidualCoder::new(&padded, 120, config.bit_depth, presets.0, lambda);
        let mask = FirstPass::new(config.bit_depth, false)
            .split_mask(
                writer.syntax(),
                &residual,
                Some(&motion),
                (0, 0, SIDE),
                presets,
            )
            .unwrap();
        [64, 32, 16]
            .into_iter()
            .flat_map(|s| {
                (0..SIDE * SIDE / (s * s)).map(move |i| (i * s % SIDE, i * s / SIDE * s, s))
            })
            .filter(|&(x, y, s)| mask.should_split(x, y, s))
            .collect()
    }

    fn texture(x: usize, y: usize) -> u16 {
        60 + ((7 * x * x + 13 * y * y + 5 * x * y) % 97) as u16
    }

    #[test]
    fn a_smooth_change_of_a_moving_area_keeps_one_block() {
        let shaded = |x: usize, y: usize| texture(x + 3, y) + (x + y) as u16 / 8;
        assert_eq!(splits(texture, shaded, |_| 3), []);
    }

    #[test]
    fn only_the_squares_on_the_edge_of_two_motions_split() {
        let vector = |x: usize| if x < 40 { 3 } else { -5 };
        let moved = |x: usize, y: usize| texture((x as i32 + i32::from(vector(x))) as usize, y);
        let expected = [
            (0, 0, 64),
            (32, 0, 32),
            (32, 32, 32),
            (32, 0, 16),
            (32, 16, 16),
            (32, 32, 16),
            (32, 48, 16),
        ];
        assert_eq!(splits(texture, moved, vector), expected);
    }

    #[test]
    fn the_cost_ranks_transforms_by_the_shape_of_the_residual() {
        let bits = BitDepth::Eight;
        let lambda = Lambda::from_qindex(120, bits).unwrap();
        let cost = |kind, row: [i32; 8]| {
            let transform = ForwardTransform2d::new(3, 3, kind, kind, bits).unwrap();
            let residual: Vec<i32> = (0..64).map(|i| row[i % 8] * row[i / 8]).collect();
            let mut coeffs = vec![0; 64];
            let kernels = kernels();
            kernels
                .forward_transform_2d(&transform, &residual, &mut coeffs)
                .unwrap();
            coefficient_cost(&coeffs, lambda, (3, 3))[0]
        };
        let [dct, adst] = [InverseTransform1dType::Dct, InverseTransform1dType::Adst]
            .map(InverseTransform2dDim::Kernel);
        assert!(cost(dct, [6; 8]) < cost(adst, [6; 8]));
        let growing = [1, 2, 3, 5, 6, 7, 8, 8];
        assert!(cost(adst, growing) < cost(dct, growing));
    }
}
