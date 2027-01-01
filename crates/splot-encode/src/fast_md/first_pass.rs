// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The first partition pass, from one transform for each block of at most 64x64
//! and for each such part of a larger one: the squares of camera content and their halves here, the blocks of a screen frame in
//! [`super::screen_tree`].
//!
//! A sum of absolute differences does not see what a large transform saves on
//! a smooth residual, so it splits moving flat areas too much.

use core::array::from_fn;

use splot_core::simd::SimdBackend;
use splot_recon::{InverseTransform1dType, InverseTransform2dDim};

use super::partition::FastSplitMask;
use super::*;
use crate::encoder_syntax::LumaRect;
use crate::kernels::{
    ForwardTransform2d, Quantizer, average_residual, limited_energy, residual_energy,
};
use crate::mode_decision::md_cache::screen_tools_enabled;
use crate::motion_search::OpenLoopVectors;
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
/// without a residual. At 2 the bound is exact, because two halves cost at
/// least two leaves. At 8 preset 10 does 5% more work for 0.6% fewer bits.
const SPLIT_FLOOR: u64 = 16;

/// What two halves cost above their leaves, in 1/256 bit. At 0 preset 10 codes
/// 0.1% more bits for 1% more work.
const HALVES_COST: u64 = 4 << 8;

/// The rate of a second vector in 1/256 bit: about two bits, because it often
/// follows its neighbours.
const SECOND_VECTOR_COST: f32 = 512.0;

pub(super) const MAX_SIDE: usize = 64;

pub(super) type Costed<T> = core::result::Result<T, TileWriterError>;

/// The transforms and the buffers of the pass, reused across the superblocks of
/// a tile.
pub(crate) struct FirstPass {
    /// The DCTs by log2 height and log2 width, from 4 to 64 samples.
    transforms: [[Option<ForwardTransform2d>; 5]; 5],
    pub(super) residual: Vec<i32>,
    other: Vec<i32>,
    coeffs: Vec<i32>,
    pub(super) palette: PaletteSearch,
}

/// What the blocks of one superblock share.
pub(super) struct Pass<'a> {
    pub(super) syntax: &'a mut IntraTileSyntax,
    pub(super) frame: (usize, usize),
    motion: Option<&'a MotionSearch>,
    /// [`IntraTileSyntax::ref_backward_mask`] when the preset codes compounds, TIP
    /// and optical flow, or else 0. Without TIP an average costs a second vector,
    /// and without optical flow large blocks predict worse than the pass expects.
    later: u16,
    pub(super) lambda: Lambda,
    /// The cost of a leaf without a residual, in 1/256 bit.
    leaf_cost: u64,
    pub(super) min_side: usize,
    pub(super) max_side: usize,
    pub(super) buffers: &'a mut FirstPass,
    mask: FastSplitMask,
}

impl FirstPass {
    /// Whether the pass gives the partition of these frames: lossy camera
    /// content.
    pub(super) fn serves(preset: &PresetParams, lossless: bool) -> bool {
        !(screen_tools_enabled(preset) || lossless)
    }

    pub(crate) fn new(bit_depth: BitDepth) -> Self {
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        let transform = |log2_h: usize, log2_w: usize| {
            let (w, h) = (log2_w as u32 + 2, log2_h as u32 + 2);
            ForwardTransform2d::new(w, h, dct, dct, bit_depth).ok()
        };
        let area = MAX_SIDE * MAX_SIDE;
        Self {
            transforms: from_fn(|log2_h| from_fn(|log2_w| transform(log2_h, log2_w))),
            residual: vec![0; area],
            other: vec![0; area],
            coeffs: vec![0; area / 4],
            palette: PaletteSearch::default(),
        }
    }

    /// The split mask of the superblock `(left, top, side)`: a square splits
    /// when its four quadrants cost less, and into two halves when these cost
    /// less than both.
    pub(super) fn split_mask(
        &mut self,
        syntax: &mut IntraTileSyntax,
        lambda: Lambda,
        motion: Option<&MotionSearch>,
        (left, top, side): (usize, usize, usize),
        (preset, context, opfl_active): (&PresetParams, PresetContext, bool),
    ) -> Costed<FastSplitMask> {
        let mut pass = Pass::new(self, syntax, lambda, (preset, context));
        (pass.motion, pass.mask) = (motion, FastSplitMask::new(left, top));
        if preset.compound_candidates > 0 && preset.tip > 0 && opfl_active {
            pass.later = pass.syntax.ref_backward_mask();
        }
        pass.min_side = pass.min_side.max(8);
        pass.square((left, top, side))?;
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
            later: 0,
            lambda,
            leaf_cost: u64::from(preset.pd0_leaf_bits) << 8,
            min_side: 1 << preset.min_block_log2.at(context),
            max_side: 1 << preset.max_block_log2,
            buffers,
            mask: FastSplitMask::new(0, 0),
        }
    }

    /// The cost of the best tree of `(x, y, s)` in 1/256 bit, and the lookahead
    /// vector of the square; marks the squares that split.
    fn square(
        &mut self,
        (x, y, s): (usize, usize, usize),
    ) -> Costed<(u64, Option<OpenLoopVectors>)> {
        if x >= self.frame.0 || y >= self.frame.1 {
            return Ok((0, None));
        }
        let rect = (x, y, s, s);
        let vector = self.vector(rect);
        let half = s / 2;
        let whole = s <= MAX_SIDE || x + half < self.frame.0 && y + half < self.frame.1;
        let leaf = if s <= self.max_side && whole {
            self.leaf(rect, vector)?
        } else {
            u64::MAX
        };
        let flat = leaf <= SPLIT_FLOOR * self.leaf_cost;
        let large = s > MAX_SIDE;
        let homogeneous = if large {
            self.motion
                .and_then(|motion| {
                    motion
                        .open_loop()
                        .iter()
                        .flatten()
                        .filter_map(|field| field.region_stats((x, y, s)))
                        .min_by_key(|region| region.sum_sad)
                })
                .is_some_and(|region| {
                    region.max_mv_l1_spread <= 4
                        && u64::from(region.max_child_sad)
                            <= 2 * u64::from(region.min_child_sad) + ((s * s) as u64 / 64)
                })
        } else {
            true
        };
        if flat && (!large || homogeneous) {
            self.mask.set_flat((x, y, s));
        }
        if s <= self.min_side || (flat && (!large || homogeneous)) {
            return Ok((leaf, vector));
        }
        let (mut costs, mut vectors) = ([0; 4], [vector; 5]);
        let mut split = 0u64;
        for (i, (dx, dy)) in [(0, 0), (half, 0), (0, half), (half, half)]
            .into_iter()
            .enumerate()
        {
            if split >= leaf && !large {
                return Ok((leaf, vector));
            }
            (costs[i], vectors[i]) = self.square((x + dx, y + dy, half))?;
            split = split.saturating_add(costs[i]);
        }
        let (all_quads_flat, quads_uniform) = if large {
            let mut all_flat = true;
            let (mut min_q, mut max_q) = (u64::MAX, 0u64);
            for (i, (dx, dy)) in [(0, 0), (half, 0), (0, half), (half, half)]
                .into_iter()
                .enumerate()
            {
                if x + dx < self.frame.0 && y + dy < self.frame.1 {
                    all_flat &= self.mask.is_flat((x + dx, y + dy, half));
                    min_q = min_q.min(costs[i]);
                    max_q = max_q.max(costs[i]);
                }
            }
            let uniform = min_q != u64::MAX
                && max_q <= 2u64.saturating_mul(min_q).saturating_add(self.leaf_cost);
            (all_flat, uniform)
        } else {
            (true, true)
        };
        let block_none =
            large && self.motion.is_some() && !homogeneous && (!all_quads_flat || !quads_uniform);
        if !block_none && flat && large && (all_quads_flat || quads_uniform) {
            self.mask.set_flat((x, y, s));
        }
        if split < leaf || block_none {
            self.mask.set_split((x, y, s));
        }
        let mut best = if block_none { split } else { split.min(leaf) };
        if s <= self.max_side && x + s <= self.frame.0 && y + s <= self.frame.1 {
            best = self.cut((x, y, s), best, &costs, &vectors)?;
        }
        Ok((best, vector))
    }

    /// The lookahead vector of the square `rect`: above [`MAX_SIDE`], the one of
    /// its quadrants with the lowest SAD.
    fn vector(&self, rect: LumaRect) -> Option<OpenLoopVectors> {
        let (motion, (x, y, s, _)) = (self.motion?, rect);
        if s <= MAX_SIDE {
            return motion.open_loop_vectors(rect, self.later);
        }
        let half = s / 2;
        let vectors = [(x, y), (x + half, y), (x, y + half), (x + half, y + half)]
            .map(|(x, y)| self.vector((x, y, half, half)));
        self.least_sad(rect, vectors)?.1
    }

    /// The parts of at most [`MAX_SIDE`] of a larger `rect` that start inside the
    /// frame.
    pub(super) fn parts(
        &self,
        (left, top, w, h): LumaRect,
    ) -> impl Iterator<Item = LumaRect> + use<> {
        let (right, bottom) = ((left + w).min(self.frame.0), (top + h).min(self.frame.1));
        let (w, h) = (w.min(MAX_SIDE), h.min(MAX_SIDE));
        (top..bottom)
            .step_by(MAX_SIDE)
            .flat_map(move |y| (left..right).step_by(MAX_SIDE).map(move |x| (x, y, w, h)))
    }

    /// Cuts `square` in two when that costs less than `best`, whole
    /// or in quadrants, and gives the lower cost. A half is one leaf or two
    /// quadrants. `costs` and `vectors` are those of the quadrants; the last
    /// vector is that of the square.
    ///
    /// The cut leaves the least error, and a quarter of what sets the two halves
    /// apart counts for it: an even error of the square needs no cut. The cut with
    /// the least error alone gains 0.3% less at preset 10. The error is a SAD, or
    /// the cost of the quadrants when the square has no vector.
    fn cut(
        &mut self,
        square: (usize, usize, usize),
        best: u64,
        costs: &[u64; 4],
        vectors: &[Option<OpenLoopVectors>; 5],
    ) -> Costed<u64> {
        let candidates = [
            (Partition::Horz, [[0, 1], [2, 3]]),
            (Partition::Vert, [[0, 2], [1, 3]]),
        ]
        .map(|(cut, pairs)| {
            let rects = halves((square.0, square.1, square.2, square.2), cut);
            let parts: [_; 2] = from_fn(|i| {
                let [one, other] = pairs[i];
                let pair = costs[one] + costs[other];
                let vectors = [vectors[4], vectors[one], vectors[other]];
                let least = vectors[0].and_then(|_| self.least_sad(rects[i], vectors));
                let (error, vector) = least.unwrap_or((pair, None));
                (error, rects[i], vector, pair)
            });
            let (first, second) = (parts[0].0, parts[1].0);
            (first + second - first.abs_diff(second) / 4, cut, parts)
        });
        let [rows, columns] = candidates;
        let (_, cut, parts) = if columns.0 < rows.0 { columns } else { rows };
        let mut cost = HALVES_COST;
        let mut whole = [true; 2];
        for ((_, rect, vector, pair), whole) in parts.into_iter().zip(&mut whole) {
            let leaf = self.leaf(rect, vector)?;
            *whole = leaf <= pair;
            cost += leaf.min(pair);
            if cost >= best {
                return Ok(best);
            }
        }
        self.mask.set_halves(square, cut, whole);
        Ok(cost)
    }

    /// The vector of `vectors` with the lowest SAD for `rect`, after that SAD.
    fn least_sad<const N: usize>(
        &self,
        rect: LumaRect,
        vectors: [Option<OpenLoopVectors>; N],
    ) -> Option<(u64, Option<OpenLoopVectors>)> {
        let motion = self.motion?;
        let sad = |(vector, _): OpenLoopVectors| {
            if rect.2.max(rect.3) <= MAX_SIDE {
                return motion.whole_sad(vector, rect);
            }
            let mut parts = self.parts(rect);
            parts.try_fold(0, |sum, part| Some(sum + motion.whole_sad(vector, part)?))
        };
        (0..N)
            .filter(|&i| !vectors[..i].contains(&vectors[i]))
            .filter_map(|i| Some((sad(vectors[i]?)?, vectors[i])))
            .min_by_key(|&(sad, _)| sad)
    }

    /// The cost of `rect` as one leaf that `vector` predicts, alone or with its
    /// second reference, or its neighbours without one, in 1/256 bit.
    fn leaf(&mut self, rect: LumaRect, vector: Option<OpenLoopVectors>) -> Costed<u64> {
        if rect.2.max(rect.3) > MAX_SIDE {
            let mut cost = self.leaf_cost;
            for part in self.parts(rect) {
                cost += self.leaf(part, vector)? - self.leaf_cost;
            }
            return Ok(cost);
        }
        let (lambda, backend) = (self.lambda, self.syntax.samples.backend());
        let price = |coeffs: &[i32], size| coefficient_cost(backend, coeffs, lambda, size);
        let cost = self.residual_cost(rect, self.motion.zip(vector), price)?;
        Ok(self.leaf_cost + cost as u64)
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
        vector: Option<(&MotionSearch, OpenLoopVectors)>,
        price: impl Fn(&[i32], (u32, u32)) -> [f32; 2],
    ) -> Costed<f32> {
        let (_, _, w, h) = rect;
        let FirstPass {
            transforms,
            residual,
            other,
            coeffs,
            ..
        } = &mut *self.buffers;
        let (log2_w, log2_h) = (w.ilog2(), h.ilog2());
        let transform = transforms[log2_h as usize - 2][log2_w as usize - 2]
            .as_ref()
            .ok_or(TileWriterError::Shape("first pass block"))?;
        let residual = &mut residual[..w * h];
        let samples = &mut self.syntax.samples;
        let single = vector.map(|(motion, (vector, _))| (motion, vector));
        if !samples.open_loop_residual(rect, single, residual)? {
            return Ok(0.0);
        }
        let (mut residual, mut second_vector) = (&*residual, 0.0);
        if let Some((motion, (_, Some(second)))) = vector
            && motion.readable(second, rect).is_some()
        {
            let other = &mut other[..w * h];
            samples.open_loop_residual(rect, Some((motion, second)), other)?;
            let [one, both] = average_residual(samples.backend(), residual, other);
            if one.saturating_sub(both) as f32 * sample_unit(self.lambda) > SECOND_VECTOR_COST {
                (residual, second_vector) = (other, SECOND_VECTOR_COST);
            }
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
        Ok(cost + second_vector)
    }
}

/// The halves of `(x, y, w, h)` under `partition`.
pub(super) fn halves((x, y, w, h): LumaRect, partition: Partition) -> [LumaRect; 2] {
    match partition {
        Partition::Horz => [(x, y, w, h / 2), (x, y + h / 2, w, h / 2)],
        _ => [(x, y, w / 2, h), (x + w / 2, y, w / 2, h)],
    }
}

/// The cost of the DCT or ADST coefficients of a `2^log2_w x 2^log2_h` block in
/// 1/256 bit, when each costs its energy or [`LEVEL_COST`], whichever is lower,
/// and the cost of all their energy.
#[inline]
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
    use crate::preset::{Levels, PRESETS};
    use crate::{Config, Preset, SourceFrame};

    const SIDE: usize = 64;

    /// The mask of the first superblock in the frame of [`at_superblock`].
    fn mask(
        (side, height): (usize, usize),
        reference: impl Fn(usize, usize) -> u16,
        luma: impl Fn(usize, usize) -> u16,
        vector: Option<&dyn Fn(usize, usize) -> i16>,
    ) -> FastSplitMask {
        let preset = PresetParams {
            max_block_log2: side.ilog2() as u8,
            ..PRESETS[10]
        };
        let presets = (&preset, PresetContext::default(), false);
        at_superblock(
            (side, height),
            reference,
            luma,
            vector,
            |syntax, lambda, motion| {
                FirstPass::new(BitDepth::Eight)
                    .split_mask(syntax, lambda, motion, (0, 0, side), presets)
                    .unwrap()
            },
        )
    }

    /// Runs `run` at the first superblock of `side` samples in a frame of `height`
    /// rows of `luma`, twice as wide so that vectors stay inside it, after a frame of
    /// `reference`, with the full-sample vector `(vector(x, y), 0)` in the lookahead cell
    /// at `(x, y)`, or without vectors.
    fn at_superblock<T>(
        (side, height): (usize, usize),
        reference: impl Fn(usize, usize) -> u16,
        luma: impl Fn(usize, usize) -> u16,
        vector: Option<&dyn Fn(usize, usize) -> i16>,
        run: impl FnOnce(&mut IntraTileSyntax, Lambda, Option<&MotionSearch>) -> T,
    ) -> T {
        let width = 2 * side;
        let mut config = Config::new(width as u32, height as u32);
        config.preset = Preset::new(10).unwrap();
        let frame = |pts, luma: &dyn Fn(usize, usize) -> u16| {
            let samples = (0..width * height).map(|i| luma(i % width, i / width));
            let chroma = vec![128; width * height / 4];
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
        let rows = height.next_multiple_of(64);
        let padded = Source::new(&frame(1, &luma), config.chroma, width, rows);
        writer.syntax_mut().samples.set_source(&padded).unwrap();
        let lambda = Lambda::from_qindex(120, config.bit_depth).unwrap();
        let motion = vector.map(|vector| {
            let field = Arc::new(FrameMotion::from_fn(
                (width / 64, height.div_ceil(64)),
                |size, col, row| Motion {
                    sad: 0,
                    mv: [vector(col * (8 << size), row * (8 << size)), 0],
                },
            ));
            MotionSearch::new(writer.syntax(), &padded, presets, lambda, vec![Some(field)])
                .unwrap()
                .unwrap()
        });
        run(writer.syntax_mut(), lambda, motion.as_ref())
    }

    /// The squares `(x, y, side)` that split in `mask`, and how.
    fn splits(side: usize, mask: &FastSplitMask) -> Vec<((usize, usize, usize), Partition)> {
        [256, 128, 64, 32, 16]
            .into_iter()
            .flat_map(|s| {
                (0..side * side / (s * s)).map(move |i| (i * s % side, i * s / side * s, s))
            })
            .filter_map(|square| Some((square, mask.split(square)?)))
            .collect()
    }

    /// The mask of a textured frame that moves by `vector`.
    fn moved(size: (usize, usize), vector: &dyn Fn(usize, usize) -> i16) -> FastSplitMask {
        let luma = |x: usize, y: usize| texture((x as i32 + i32::from(vector(x, y))) as usize, y);
        mask(size, texture, luma, Some(vector))
    }

    fn texture(x: usize, y: usize) -> u16 {
        60 + ((7 * x * x + 13 * y * y + 5 * x * y) % 97) as u16
    }

    #[test]
    fn a_smooth_change_of_a_moving_area_keeps_one_block() {
        for side in [64, 128, 256] {
            let shaded = |x, y| texture(x + 3, y) + ((x + y) * 8 / side) as u16;
            let mask = mask((side, side), texture, shaded, Some(&|_, _| 3));
            assert_eq!(splits(side, &mask), []);
            assert_eq!(mask.is_flat((0, 0, side)), side == 64, "one transform");
        }
    }

    #[test]
    fn only_the_blocks_on_the_edge_of_two_motions_split() {
        let expected = [
            (0, 0, 64),
            (32, 0, 32),
            (32, 32, 32),
            (32, 0, 16),
            (32, 16, 16),
            (32, 32, 16),
            (32, 48, 16),
        ];
        let mask = moved((SIDE, SIDE), &|x, _| if x < 40 { 3 } else { -5 });
        let expected = expected.map(|square| (square, Partition::Vert));
        assert_eq!(splits(SIDE, &mask), expected);
        assert!(!mask.keeps_half((32, 0), (5, 6)), "it has quadrants");
        assert!(mask.is_flat((0, 0, 32)) && !mask.is_flat((32, 0, 32)));
    }

    #[test]
    fn a_superblock_of_256_splits_only_at_the_edge_of_two_motions() {
        let mask = moved((256, 256), &|x, _| if x < 192 { 3 } else { -5 });
        let expected = [(0, 0, 256), (128, 0, 128), (128, 128, 128)];
        let expected = expected.map(|square| (square, Partition::Vert));
        assert_eq!(splits(256, &mask), expected);
        assert!(mask.keeps_half((0, 0), (7, 8)) && !mask.keeps_half((128, 0), (7, 8)));
        assert!(mask.keeps_half((192, 128), (6, 7)));
    }

    #[test]
    fn a_large_block_at_the_bottom_edge_needs_its_middle_inside_the_frame() {
        for (height, expected) in [(160, None), (128, Some(Partition::Split))] {
            let mask = moved((256, height), &|_, _| 3);
            assert_eq!(mask.split((0, 0, 256)), expected, "{height} rows");
            assert_eq!(mask.split((0, 0, 128)), None, "{height} rows");
        }
    }

    #[test]
    fn an_edge_through_the_middle_leaves_two_halves() {
        let root = (0, 0, SIDE);
        for (cut, mask, second) in [
            (
                Partition::Horz,
                moved((SIDE, SIDE), &|_, y| if y < 32 { 3 } else { 9 }),
                (0, 32),
            ),
            (
                Partition::Vert,
                moved((SIDE, SIDE), &|x, _| if x < 32 { 3 } else { 9 }),
                (32, 0),
            ),
        ] {
            let size = if cut == Partition::Horz {
                (6, 5)
            } else {
                (5, 6)
            };
            assert_eq!(splits(SIDE, &mask), [(root, cut)]);
            assert!(mask.keeps_half((0, 0), size) && mask.keeps_half(second, size));
            assert!(!mask.keeps_half((0, 0), (size.1, size.0)), "the other cut");
        }
        let corner = moved((SIDE, SIDE), &|x, y| [3, 9 - x as i16 / 32 * 14][y / 32]);
        assert_eq!(splits(SIDE, &corner), [(root, Partition::Horz)]);
        assert!(corner.keeps_half((0, 0), (6, 5)) && !corner.keeps_half((0, 32), (6, 5)));
    }

    #[test]
    fn a_leaf_takes_a_second_vector_only_where_the_average_is_better() {
        let both = |x: usize, y: usize| (texture(x + 3, y) + texture(x + 9, y)).div_ceil(2);
        let one = |x: usize, y: usize| texture(x + 3, y);
        let still: &dyn Fn(usize, usize) -> i16 = &|_, _| 3;
        for (luma, averages) in [(both as fn(usize, usize) -> u16, true), (one, false)] {
            at_superblock(
                (SIDE, SIDE),
                texture,
                luma,
                Some(still),
                |syntax, lambda, motion| {
                    let mut buffers = FirstPass::new(BitDepth::Eight);
                    let presets = (&PRESETS[10], PresetContext::default());
                    let mut pass = Pass::new(&mut buffers, syntax, lambda, presets);
                    pass.motion = motion;
                    let mut cost = |second| {
                        let vectors = Some(((0, (3, 0)), second));
                        pass.leaf((0, 0, 32, 32), vectors).unwrap() - pass.leaf_cost
                    };
                    let (alone, pair) = (cost(None), cost(Some((0, (9, 0)))));
                    if averages {
                        let second_vector = SECOND_VECTOR_COST as u64;
                        assert!(
                            (second_vector..alone / 2).contains(&pair),
                            "{pair} of {alone}"
                        );
                    } else {
                        assert_eq!(pair, alone);
                    }
                },
            );
        }
    }

    #[test]
    fn a_frame_without_vectors_cuts_texture_from_flat_samples() {
        let below = mask(
            (SIDE, SIDE),
            texture,
            |x, y| if y < 32 { 90 } else { texture(x, y) },
            None,
        );
        let beside = mask(
            (SIDE, SIDE),
            texture,
            |x, y| if x < 32 { 90 } else { texture(x, y) },
            None,
        );
        assert_eq!(below.split((0, 0, SIDE)), Some(Partition::Horz));
        assert!(below.keeps_half((0, 0), (6, 5)));
        assert_eq!(beside.split((0, 0, SIDE)), Some(Partition::Vert));
        assert!(beside.keeps_half((0, 0), (5, 6)));
    }

    #[test]
    fn only_lossy_camera_content_takes_the_levels_of_the_transforms() {
        let with = |set: fn(&mut PresetParams)| {
            let mut preset = PRESETS[6];
            set(&mut preset);
            preset
        };
        let camera = with(|_| {});
        let every = with(|preset| preset.pd_window = Levels::all(255));
        let window = with(|preset| {
            preset.pd_window = Levels::all(6);
            preset.fast_partition = Levels::all(0);
        });
        let screen = with(|preset| preset.intrabc = true);
        let still: &dyn Fn(usize, usize) -> i16 = &|_, _| 3;
        for (name, preset, qindex, vector, expected) in [
            ("motion", &camera, 120, Some(still), Some(true)),
            ("no motion", &camera, 120, None, Some(true)),
            ("lossless", &camera, 0, None, Some(false)),
            ("screen tools", &screen, 120, None, Some(false)),
            ("the window alone", &window, 120, Some(still), Some(true)),
            ("the window without motion", &window, 120, None, None),
            ("fast partition alone", &every, 120, None, Some(true)),
        ] {
            let moved = |x, y| texture(x + 3, y);
            let levels = at_superblock(
                (SIDE, SIDE),
                texture,
                moved,
                vector,
                |syntax, lambda, motion| {
                    let coder =
                        SourceResidualCoder::new((1, 1), qindex, BitDepth::Eight, preset, lambda);
                    let rect = Some((0, 0, SIDE));
                    let presets = (preset, PresetContext::default());
                    let open_loop = (motion, &[][..]);
                    guide_levels(&mut None, syntax, &coder, open_loop, rect, lambda, presets)
                        .unwrap()
                },
            );
            assert_eq!(
                levels.map(|levels| levels.cuts.is_some()),
                expected,
                "{name}"
            );
        }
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
