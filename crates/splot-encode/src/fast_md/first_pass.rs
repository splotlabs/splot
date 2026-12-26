// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The first partition pass, from one transform per block: the squares of camera
//! content here, the blocks of a screen key frame in [`super::screen_tree`].
//!
//! A sum of absolute differences does not see what a large transform saves on
//! a smooth residual, so it splits moving flat areas too much.

use core::array::from_fn;

use splot_core::simd::SimdBackend;
use splot_recon::{InverseTransform1dType, InverseTransform2dDim};

use super::partition::FastSplitMask;
use super::*;
use crate::encoder_syntax::LumaRect;
use crate::kernels::{ForwardTransform2d, Quantizer, limited_energy, residual_energy};
use crate::motion_search::WholeVector;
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
    pub(super) palette: PaletteSearch,
}

/// What the blocks of one superblock share.
pub(super) struct Pass<'a> {
    pub(super) syntax: &'a mut IntraTileSyntax,
    pub(super) frame: (usize, usize),
    motion: Option<&'a MotionSearch>,
    pub(super) lambda: Lambda,
    /// The cost of a leaf without a residual, in 1/256 bit.
    leaf_cost: u64,
    pub(super) min_side: usize,
    pub(super) max_side: usize,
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
            palette: PaletteSearch::default(),
        }
    }

    /// The split mask of the superblock `(left, top, side)`: a square splits
    /// when its four quadrants cost less.
    pub(super) fn split_mask(
        &mut self,
        syntax: &mut IntraTileSyntax,
        lambda: Lambda,
        motion: Option<&MotionSearch>,
        (left, top, side): (usize, usize, usize),
        (preset, context): (&PresetParams, PresetContext),
    ) -> core::result::Result<FastSplitMask, TileWriterError> {
        let mut pass = Pass::new(self, syntax, lambda, (preset, context));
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
        syntax: &'a mut IntraTileSyntax,
        lambda: Lambda,
        (preset, context): (&PresetParams, PresetContext),
    ) -> Self {
        let (rows4, cols4) = syntax.mi_dimensions();
        Self {
            syntax,
            frame: (cols4 * 4, rows4 * 4),
            motion: None,
            lambda,
            leaf_cost: u64::from(preset.pd0_leaf_bits) << 8,
            min_side: (1 << preset.min_block_log2.at(context)).min(MAX_SIDE),
            max_side: 1 << preset.max_block_log2,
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
            let backend = self.syntax.samples.backend();
            let price = |coeffs: &[i32], size| coefficient_cost(backend, coeffs, lambda, size);
            let rect = (x, y, s, s);
            let vector = self
                .motion
                .and_then(|motion| Some((motion, motion.open_loop_vector(rect)?)));
            self.leaf_cost + self.residual_cost(rect, vector, price)? as u64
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

    /// `D / lambda + R` of the [`Samples::open_loop_residual`] of `rect` coded
    /// with one transform, in 1/256 bit. `price` gives the cost of the
    /// coefficients of a `2^log2_w x 2^log2_h` block and of all their energy. The
    /// coefficients that a 64-point transform drops cost their energy: the squared
    /// error of 64x64 samples of 10 bits is under `2^32`.
    ///
    /// [`Samples::open_loop_residual`]: crate::encoder_syntax::Samples::open_loop_residual
    pub(super) fn residual_cost(
        &mut self,
        rect: LumaRect,
        vector: Option<(&MotionSearch, WholeVector)>,
        price: impl Fn(&[i32], (u32, u32)) -> [f32; 2],
    ) -> core::result::Result<f32, TileWriterError> {
        let (_, _, w, h) = rect;
        let FirstPass {
            transforms,
            residual,
            coeffs,
            ..
        } = &mut *self.buffers;
        let (log2_w, log2_h) = (w.ilog2(), h.ilog2());
        let transform = transforms[log2_h as usize - 2][log2_w as usize - 2]
            .as_ref()
            .ok_or(TileWriterError::Shape("first pass block"))?;
        let residual = &mut residual[..w * h];
        let samples = &mut self.syntax.samples;
        if !samples.open_loop_residual(rect, vector, residual)? {
            return Ok(0.0);
        }
        let coeffs = &mut coeffs[..transform.coeff_width() * transform.coeff_height()];
        kernels()
            .forward_transform_2d(samples.backend(), transform, residual, coeffs)
            .map_err(kernel)?;

        let [mut cost, coded] = price(coeffs, (log2_w, log2_h));
        if w.max(h) == MAX_SIDE {
            let sse = residual_energy(samples.backend(), residual);
            cost += (sse as f32 * sample_unit(self.lambda) - coded).max(0.0);
        }
        Ok(cost)
    }
}

/// The cost of the DCT or ADST coefficients of a `2^log2_w x 2^log2_h` block in
/// 1/256 bit, when each costs its energy or [`LEVEL_COST`], whichever is lower,
/// and the cost of all their energy.
pub(super) fn coefficient_cost(
    backend: SimdBackend,
    coeffs: &[i32],
    lambda: Lambda,
    size: (u32, u32),
) -> [f32; 2] {
    let in_bits = coefficient_unit(lambda, size);
    limited_energy(backend, coeffs, LEVEL_COST as f32 / in_bits).map(|energy| energy * in_bits)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gop::{frame_tools, plan};
    use crate::headers::FrameFilterParams;
    use crate::intra_frame::IntraFrameCoder;
    use crate::kernels::motion::Motion;
    use crate::padded_source::Source;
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
        let mut writer =
            KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
        let padded = Source::new(&frame(1, &luma), config.chroma, WIDTH, SIDE);
        writer.syntax_mut().samples.set_source(&padded).unwrap();
        let lambda = Lambda::from_qindex(120, config.bit_depth).unwrap();
        let field = Arc::new(FrameMotion::from_fn((2, 1), |size, col, _| Motion {
            sad: 0,
            mv: [vector(col * (8 << size)), 0],
        }));
        let motion =
            MotionSearch::new(writer.syntax(), &padded, presets, lambda, vec![Some(field)])
                .unwrap()
                .unwrap();
        let mask = FirstPass::new(config.bit_depth, false)
            .split_mask(
                writer.syntax_mut(),
                lambda,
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
                .forward_transform_2d(
                    crate::test_simd_backend(),
                    &transform,
                    &residual,
                    &mut coeffs,
                )
                .unwrap();
            coefficient_cost(crate::test_simd_backend(), &coeffs, lambda, (3, 3))[0]
        };
        let [dct, adst] = [InverseTransform1dType::Dct, InverseTransform1dType::Adst]
            .map(InverseTransform2dDim::Kernel);
        assert!(cost(dct, [6; 8]) < cost(adst, [6; 8]));
        let growing = [1, 2, 3, 5, 6, 7, 8, 8];
        assert!(cost(adst, growing) < cost(dct, growing));
    }
}
