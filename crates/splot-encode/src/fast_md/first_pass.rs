// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The first partition pass of camera content, from one transform per square.
//!
//! A sum of absolute differences does not see what a large transform saves on
//! a smooth residual, so it splits moving flat areas too much.

use splot_recon::{InverseTransform1dType, InverseTransform2dDim};

use super::partition::FastSplitMask;
use super::*;
use crate::kernels::{BlockDims, ForwardTransform2d, Quantizer, limited_energy};

/// The price of a coded coefficient in 1/256 bit: 1200 of rate and 185 of
/// distortion.
///
/// The rate is the slope of a weighted least-squares line through 10001 final
/// luma blocks of this encoder (two clips, four quantizers). The slope of each
/// transform size alone is between 1181 and 1223. The distortion is that of a
/// uniform quantizer, `q^2 / 12`, over `lambda = 0.1155 * q^2` per bit.
const LEVEL_COST: u64 = 1385;

/// A square tries its quadrants when it costs more than this many leaves
/// without a residual. At 4 the bound is exact, because four quadrants cost at
/// least four leaves. At 16 preset 10 does 3% less work for 0.3% more bits.
const SPLIT_FLOOR: u64 = 16;

const MAX_SIDE: usize = 64;

/// The transforms and the buffers of the pass, reused across the superblocks of
/// a tile.
pub(super) struct FirstPass {
    /// The transforms of the sides 8 to 64.
    transforms: [ForwardTransform2d; 4],
    residual: Vec<i32>,
    coeffs: Vec<i32>,
    scratch: Vec<i32>,
    predictions: Vec<u16>,
}

/// What the squares of one superblock share.
struct Pass<'a> {
    /// The luma samples, padded by a superblock on the right and below, and
    /// their stride.
    source: (&'a [u16], usize),
    frame: (usize, usize),
    motion: Option<&'a MotionSearch>,
    lambda: Lambda,
    /// The cost of a leaf without a residual, in 1/256 bit.
    leaf_cost: u64,
    min_side: usize,
    max_side: usize,
    /// The DC prediction of a square without neighbours.
    mid_sample: u16,
    buffers: &'a mut FirstPass,
    mask: FastSplitMask,
}

impl FirstPass {
    pub(super) fn new(bit_depth: BitDepth) -> core::result::Result<Self, TileWriterError> {
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        let transform =
            |log2| ForwardTransform2d::new(log2, log2, dct, dct, bit_depth).map_err(kernel);
        let area = MAX_SIDE * MAX_SIDE;
        Ok(Self {
            transforms: [transform(3)?, transform(4)?, transform(5)?, transform(6)?],
            residual: vec![0; area],
            coeffs: vec![0; area / 4],
            scratch: Vec::new(),
            predictions: vec![0; 3 * area],
        })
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
        let (rows4, cols4) = syntax.mi_dimensions();
        let (luma, stride, ..) = coder.source.luma();
        let mut pass = Pass {
            source: (luma, stride),
            frame: (cols4 * 4, rows4 * 4),
            motion,
            lambda: coder.lambda,
            leaf_cost: u64::from(preset.pd0_leaf_bits) << 8,
            min_side: (1 << preset.min_block_log2.at(context)).clamp(8, MAX_SIDE),
            max_side: 1 << preset.max_block_log2,
            mid_sample: 1 << (coder.bit_depth.bits() - 1),
            buffers: self,
            mask: FastSplitMask::new(left, top),
        };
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

impl Pass<'_> {
    /// The cost of the best quadtree of `(x, y, s)` in 1/256 bit; marks the
    /// squares that split.
    fn square(
        &mut self,
        (x, y, s): (usize, usize, usize),
    ) -> core::result::Result<u64, TileWriterError> {
        if x >= self.frame.0 || y >= self.frame.1 {
            return Ok(0);
        }
        let leaf = if s <= self.max_side {
            self.leaf_cost + self.residual_cost((x, y, s))?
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

    /// `D / lambda + R` of the residual of `(x, y, s)` coded with one
    /// transform, in 1/256 bit: each coefficient costs its energy or
    /// [`LEVEL_COST`], whichever is lower. The coefficients that a 64-point
    /// transform drops cost their energy.
    fn residual_cost(
        &mut self,
        (x, y, s): (usize, usize, usize),
    ) -> core::result::Result<u64, TileWriterError> {
        let dims = BlockDims::new(s, s).map_err(kernel)?;
        let (luma, stride) = self.source;
        let source = &luma[y * stride + x..];
        let FirstPass {
            transforms,
            residual,
            coeffs,
            scratch,
            predictions,
        } = &mut *self.buffers;
        let open_loop = self
            .motion
            .and_then(|motion| motion.open_loop_prediction((x, y, s, s)));
        let (prediction, pred_stride) = open_loop.unwrap_or_else(|| {
            let samples = (luma, stride, self.mid_sample);
            (
                predict_from_source(samples, (x, y, s), dims, predictions),
                s,
            )
        });
        let log2 = s.ilog2();
        let transform = &transforms[log2 as usize - 3];
        let residual = &mut residual[..s * s];
        kernels().residual(source, stride, prediction, pred_stride, dims, residual);
        let coeffs = &mut coeffs[..transform.coeff_width() * transform.coeff_height()];
        transform
            .forward_fast_dct_in(residual, coeffs, Some(scratch))
            .map_err(kernel)?;

        let [mut cost, coded] = coefficient_cost(coeffs, self.lambda, (log2, log2));
        if s == MAX_SIDE {
            let sse = kernels().sse(source, stride, prediction, pred_stride, dims);
            let per_bit = self.lambda.sse_per_bit_q16().max(1) as f32;
            cost += (sse as f32 * (16_777_216.0 / per_bit) - coded).max(0.0);
        }
        Ok(cost as u64)
    }
}

/// The cost of the DCT or ADST coefficients of a `2^log2_w x 2^log2_h` block in
/// 1/256 bit, when each costs its energy or [`LEVEL_COST`], whichever is lower,
/// and the cost of all their energy.
pub(super) fn coefficient_cost(
    coeffs: &[i32],
    lambda: Lambda,
    (log2_w, log2_h): (u32, u32),
) -> [f32; 2] {
    let dq_denom = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
    let in_bits = 65536.0 / lambda.coefficient_q8(dq_denom).max(1) as f32;
    limited_energy(coeffs, LEVEL_COST as f32 / in_bits).map(|energy| energy * in_bits)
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
        let mask = FirstPass::new(config.bit_depth)
            .unwrap()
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
