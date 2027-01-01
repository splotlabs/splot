// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The partition of a screen superblock from a first pass: every block that
//! halves reach costs the least of a transform, an exact copy, and a palette,
//! and the cheapest tree of halves is the partition. In an inter frame the
//! blocks are squares, and three motion vectors compete too.

use super::first_pass::{
    Costed, FirstPass, LEVEL_COST, LEVEL_DISTORTION, MAX_SIDE, Pass, coefficient_unit, halves,
    sample_unit,
};
use super::*;
use crate::encoder_syntax::{LumaRect, PALETTE_COLORS};
use crate::intrabc::BvSearch;
use crate::motion_search::WholeVector;

/// The rate of `NONE` or of one halving in 1/256 bit. This and the next two are
/// means over the 27498 luma leaves of key frames that a search of all halves
/// and quadrants chose, on four clips at three quantizers.
const PARTITION_COST: f32 = 256.0;
/// The rate of an intra leaf without its coefficients.
const INTRA_COST: f32 = 5.8 * 256.0;
/// The rate of an IntraBC leaf that is an exact copy.
const COPY_COST: f32 = 6.3 * 256.0;
/// The cost up to which a block stays whole: that of four intra leaves without
/// coefficients. Half of it for a still superblock changes no result by 0.1%.
const WHOLE_COST: f32 = 4.0 * (PARTITION_COST + INTRA_COST);
/// The rate of an inter leaf at the zero vector. This and the next two are means
/// over the 205645 leaves of inter frames that this search chose at presets 8 to
/// 10, on four clips at four quantizers.
const ZERO_COST: f32 = 1.5 * 256.0;
/// The rate of an inter leaf at another vector: most repeat that of a neighbour.
const MOVED_COST: f32 = 4.9 * 256.0;
/// What an intra or a copy leaf costs more in an inter frame.
const INTER_FRAME_COST: f32 = 2.6 * 256.0;
/// The share of the lambda that prices an inter frame. On two screen clips 35
/// costs up to 1.0% more bits and 70 up to 1.0% less, but at 100 the text of one
/// frame loses 6.6 dB.
const INTER_LAMBDA_PCT: u16 = 50;
/// The literals of the smallest palette: a size-2 palette of 8-bit samples.
const PALETTE_LITERALS: f32 = 15.0 * 256.0;
/// The log2 of the cost of one quantizer step of error, `q^2`, over `lambda =
/// 0.1155 * q^2` per bit.
const STEP_LOG2: f32 = 11.114;
/// The palettes of a search with trials. A `side` of 16 costs 1.6% more bits on
/// one of four screen clips.
const SEARCHED_PALETTES: Palettes = Palettes {
    sizes: &[2, 4, PALETTE_COLORS],
    values: 64,
    side: 32,
};
/// The palettes that a single-pass leaf can take. A `side` of 32 costs 1% to 2%
/// more bits on three of four screen clips and 2% to 9% more work on all.
const SINGLE_PASS_PALETTES: Palettes = Palettes {
    sizes: &[PALETTE_COLORS],
    values: 32,
    side: 16,
};
/// The vector of a block that does not move, in the first reference.
const STILL: WholeVector = (0, (0, 0));

/// The palettes that the pass prices.
struct Palettes {
    /// The numbers of colors, ascending.
    sizes: &'static [usize],
    /// The most distinct values of a block.
    values: usize,
    /// The longest side of a block.
    side: usize,
}

/// The cheapest tree of one block.
#[derive(Clone, Copy)]
struct Node {
    cost: f32,
    partition: Partition,
    /// The reference whose samples give the block its cost as one leaf, or `-1`.
    reference: i8,
}

/// The cheapest luma tree of a `64x64`, `128x128`, or `256x256` superblock.
pub(crate) struct ScreenTree {
    origin: (usize, usize),
    sb_side: usize,
    /// 1024-slot storage per `64x64` quadrant followed by 25 slots for `> 64` nodes.
    nodes: Vec<Option<Node>>,
}

impl ScreenTree {
    fn top_slot(&self, (x, y, width, height): LumaRect) -> Option<usize> {
        let (dx, dy) = (x.checked_sub(self.origin.0)?, y.checked_sub(self.origin.1)?);
        if dx >= self.sb_side || dy >= self.sb_side || width.max(height) <= MAX_SIDE {
            return None;
        }
        let quads = self.sb_side / MAX_SIDE;
        let base = quads * quads * 1024;
        let idx = match (width, height) {
            (256, 256) if dx == 0 && dy == 0 => 0,
            (256, 128) => 1 + (dy >> 7),
            (128, 256) => 3 + (dx >> 7),
            (128, 128) => 5 + ((dy >> 7) << 1) + (dx >> 7),
            (128, 64) => 9 + ((dy >> 6) << 1) + (dx >> 7),
            (64, 128) => 17 + ((dy >> 7) << 2) + (dx >> 6),
            _ => return None,
        };
        Some(base + idx)
    }

    fn slot(&self, rect: LumaRect) -> Option<usize> {
        let (x, y, width, height) = rect;
        if width.max(height) > MAX_SIDE {
            return self.top_slot(rect);
        }
        let (dx, dy) = (x.checked_sub(self.origin.0)?, y.checked_sub(self.origin.1)?);
        if dx >= self.sb_side || dy >= self.sb_side {
            return None;
        }
        let quadrant = (dy >> 6) * (self.sb_side >> 6) + (dx >> 6);
        let local = (MAX_SIDE + (dy & 63)) / height * 32 + (MAX_SIDE + (dx & 63)) / width;
        Some(quadrant * 1024 + local)
    }

    fn node(&self, rect: LumaRect) -> Option<Node> {
        self.slot(rect)
            .and_then(|s| self.nodes.get(s).copied().flatten())
    }

    fn set_node(&mut self, rect: LumaRect, node: Node) {
        if let Some(slot) = self.slot(rect).and_then(|s| self.nodes.get_mut(s)) {
            *slot = Some(node);
        }
    }

    /// The partition of the luma tree at `node`.
    pub(crate) fn partition(&self, node: PartitionNode) -> Partition {
        let (w, h) = node.dimensions().unwrap_or((self.sb_side, self.sb_side));
        let found = self.node((node.col4() * 4, node.row4() * 4, w, h));
        found.map_or(Partition::None, |found| found.partition)
    }

    /// The mask with the reference whose samples let the tree keep `rect` whole.
    /// The leaf has to search it: another reference can have a lower SAD where
    /// only a line of text is wrong, or at a vector that is no candidate.
    pub(crate) fn reference(&self, rect: LumaRect) -> u16 {
        self.node(rect)
            .filter(|node| node.partition == Partition::None && node.reference >= 0)
            .and_then(|node| 1u16.checked_shl(node.reference as u32))
            .unwrap_or(0)
    }

    /// The tree of the superblock at `root` in a lossy frame with screen tools
    /// and `pd_window` 0; `None` elsewhere, and in an inter frame that cannot
    /// read the samples of reference 0 in `motion`.
    pub(crate) fn search(
        buffers: &mut Option<FirstPass>,
        syntax: &mut IntraTileSyntax,
        coder: &SourceResidualCoder<'_>,
        (preset, context): (&PresetParams, PresetContext),
        root: PartitionNode,
        motion: Option<&MotionSearch>,
    ) -> Costed<Option<Self>> {
        let origin = (root.col4() * 4, root.row4() * 4);
        let motion = motion.filter(|motion| {
            let corner = (origin.0, origin.1, 8, 8);
            syntax.inter_frame() && motion.readable(STILL, corner).is_some()
        });
        let (sb_side, sb_h) = root.dimensions()?;
        if coder.lossless
            || !(preset.palette || preset.fsc)
            || preset.pd_window.at(context) > 0
            || syntax.inter_frame() != motion.is_some()
            || sb_side != sb_h
            || sb_side > (1usize << preset.max_block_log2)
            || !matches!(sb_side, 64 | 128 | 256)
        {
            return Ok(None);
        }
        let buffers = buffers.get_or_insert_with(|| FirstPass::new(coder.bit_depth));
        let single_pass = preset.fast_md.at(context) >= 2;
        let palettes = if single_pass {
            &SINGLE_PASS_PALETTES
        } else {
            &SEARCHED_PALETTES
        };
        let lambda_pct = match motion {
            Some(_) => INTER_LAMBDA_PCT,
            None if single_pass => INTRA_SCREEN_LAMBDA_PCT,
            None => 100,
        };
        let lambda = coder.lambda.with_scale_pct(lambda_pct);
        let quads = sb_side / MAX_SIDE;
        let top_len = usize::from(sb_side > MAX_SIDE) * 25;
        let mut search = Search {
            pass: Pass::new(buffers, syntax, lambda, (preset, context)),
            motion,
            levels: LevelPrice::new(lambda_pct),
            copies: coder.intrabc,
            palettes: preset.palette.then_some(palettes),
            tree: ScreenTree {
                origin,
                sb_side,
                nodes: vec![None; quads * quads * 1024 + top_len],
            },
        };
        search.luma((origin.0, origin.1, sb_side, sb_side))?;
        Ok(Some(search.tree))
    }
}

struct Search<'a> {
    pass: Pass<'a>,
    /// Reference 0 and the vectors of an inter frame.
    motion: Option<&'a MotionSearch>,
    levels: LevelPrice,
    copies: Option<&'a BvSearch>,
    palettes: Option<&'static Palettes>,
    tree: ScreenTree,
}

impl Search<'_> {
    fn outside(&self, (x, y, ..): LumaRect) -> bool {
        x >= self.pass.frame.0 || y >= self.pass.frame.1
    }

    /// The cost of the cheapest luma tree of `rect`.
    fn luma(&mut self, rect: LumaRect) -> Costed<f32> {
        if self.outside(rect) {
            return Ok(0.0);
        }
        if let Some(node) = self.tree.node(rect) {
            return Ok(node.cost);
        }
        let (x, y, w, h) = rect;
        let fits = x + w <= self.pass.frame.0 && y + h <= self.pass.frame.1;
        let mut best = Node {
            cost: f32::MAX,
            partition: Partition::None,
            reference: -1,
        };
        let mut exact = false;
        let small = w.max(h) <= MAX_SIDE;
        if fits && w.max(h) <= self.pass.max_side && (small || (w == h && self.motion.is_some())) {
            if let Some(motion) = self.motion {
                (best, exact) = self.inter_leaf(rect, motion)?;
            } else {
                best.cost = self.leaf(rect)?;
            }
            best.cost += PARTITION_COST;
        }
        let divisible = !exact && best.cost > WHOLE_COST;
        if divisible && w != h && !small {
            let partition = if w > h {
                Partition::Vert
            } else {
                Partition::Horz
            };
            let [first, second] = halves(rect, partition);
            let cost = PARTITION_COST + self.luma(first)? + self.luma(second)?;
            if cost < best.cost {
                (best.cost, best.partition) = (cost, partition);
            }
        } else if divisible && (self.motion.is_some() || (!small && w == h)) {
            self.quadrants(rect, &mut best)?;
        } else if divisible {
            for partition in [Partition::Horz, Partition::Vert] {
                let [first, second] = halves(rect, partition);
                let (short, long) = (first.2.min(first.3), first.2.max(first.3));
                if short < self.pass.min_side || long > 4 * short {
                    continue;
                }
                let mut cost = PARTITION_COST + self.luma(first)?;
                if !fits || cost + PARTITION_COST + INTRA_COST < best.cost {
                    cost += self.luma(second)?;
                    if cost < best.cost {
                        (best.cost, best.partition) = (cost, partition);
                    }
                }
            }
        }
        self.tree.set_node(rect, best);
        Ok(best.cost)
    }

    /// Makes the quadrants of the square `rect` its partition when they cost less
    /// than `best`: halves of halves (`<= 64`) or `Split` (`> 64`), and first the
    /// cut that a right frame edge implies. Rectangles gave up to 2.3 times the
    /// work of the squares.
    fn quadrants(&mut self, rect: LumaRect, best: &mut Node) -> Costed<()> {
        let (x, y, w, h) = rect;
        let half = w / 2;
        if half < self.pass.min_side {
            return Ok(());
        }
        let mut cost = PARTITION_COST;
        for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
            if cost < best.cost {
                cost += self.luma((x + dx, y + dy, half, half))?;
            }
        }
        if cost < best.cost {
            if w > MAX_SIDE {
                (best.cost, best.partition) = (cost, Partition::Split);
            } else {
                let (first, second) = if self.outside((x + half, y, half, h)) {
                    (Partition::Vert, Partition::Horz)
                } else {
                    (Partition::Horz, Partition::Vert)
                };
                (best.cost, best.partition) = (cost, first);
                for part in halves(rect, first) {
                    self.tree.set_node(
                        part,
                        Node {
                            cost: cost / 2.0,
                            partition: second,
                            reference: -1,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    /// Summed inter residual cost across `rect` (by `64x64` parts above `64`).
    fn whole_residual(
        &mut self,
        rect: LumaRect,
        vector: (&MotionSearch, WholeVector),
    ) -> Costed<(f32, bool)> {
        if rect.2.max(rect.3) <= MAX_SIDE {
            return self.residual(rect, Some(vector));
        }
        let (mut total, mut exact) = (0.0f32, true);
        for part in self.pass.parts(rect) {
            let (cost, part_exact) = self.residual(part, Some(vector))?;
            total += cost;
            exact &= part_exact;
        }
        Ok((total, exact))
    }

    /// `rect` as one leaf of an inter frame, and whether a vector predicts it so
    /// well that no partition can win. The vectors are those that the leaf search
    /// tries: zero, the best of the lookahead, and an exact match.
    fn inter_leaf(&mut self, rect: LumaRect, motion: &MotionSearch) -> Costed<(Node, bool)> {
        let mut best = Node {
            cost: f32::MAX,
            partition: Partition::None,
            reference: -1,
        };
        if let Some(zero) = motion.readable(STILL, rect) {
            let (cost, exact) = self.whole_residual(rect, (motion, zero))?;
            (best.cost, best.reference) = (cost + ZERO_COST, 0);
            if exact {
                return Ok((best, true));
            }
        }
        if let Some((moved, _)) = motion.open_loop_vectors(rect, 0) {
            let cost = MOVED_COST + self.whole_residual(rect, (motion, moved))?.0;
            if cost < best.cost {
                (best.cost, best.reference) = (cost, moved.0 as i8);
            }
        }
        if rect.2.max(rect.3) <= MAX_SIDE {
            if best.cost > MOVED_COST + PARTITION_COST
                && let Some((vector, ..)) =
                    motion.hash_search_cost(0, rect, MotionVector::default())
                && let Some(moved) = motion.readable((0, vector), rect)
            {
                let (cost, exact) = self.residual(rect, Some((motion, moved)))?;
                if MOVED_COST + cost < best.cost {
                    (best.cost, best.reference) = (MOVED_COST + cost, 0);
                }
                if exact {
                    return Ok((best, true));
                }
            }
            let intra = INTER_FRAME_COST + self.leaf(rect)?;
            if intra < best.cost {
                (best.cost, best.reference) = (intra, -1);
            }
        }
        Ok((best, false))
    }

    /// The cost of `rect` as one luma leaf. A 64x64 leaf codes no copy
    /// (§ 5.20.5.3).
    fn leaf(&mut self, rect: LumaRect) -> Costed<f32> {
        let intra = INTRA_COST + self.residual(rect, None)?.0;
        if intra <= COPY_COST {
            return Ok(intra);
        }
        let syntax = &*self.pass.syntax;
        let reach = |mv| syntax.copy_in_reach(rect, mv);
        let (short, long) = (rect.2.min(rect.3), rect.2.max(rect.3));
        if short < MAX_SIDE
            && let Some(copies) = self.copies
            && syntax.samples.bv_has_exact_copy(copies, rect, &reach)?
        {
            return Ok(COPY_COST);
        }
        let fits = |palettes: &&Palettes| short >= 8 && long <= palettes.side;
        match self.palettes.filter(fits) {
            Some(palettes) if intra > PALETTE_LITERALS => self.palette(rect, intra, palettes),
            _ => Ok(intra),
        }
    }

    /// The cost of `rect` as a palette leaf, or `limit` when that is lower. A
    /// palette is priced only when it can win at the rate of a smaller one.
    fn palette(&mut self, rect: LumaRect, limit: f32, palettes: &Palettes) -> Costed<f32> {
        let unit = sample_unit(self.pass.lambda);
        let backend = self.pass.syntax.samples.backend();
        let search = &mut self.pass.buffers.palette;
        let distinct = search.count_rect(&self.pass.syntax.samples, rect)?;
        if !(2..=palettes.values).contains(&distinct) {
            return Ok(limit);
        }
        let (mut best, mut rate) = (limit, PALETTE_LITERALS);
        let mut last = 0;
        for size in palettes.sizes.iter().map(|&size| size.min(distinct)) {
            if size == last {
                break;
            }
            last = size;
            let Some(palette) = search.palette(size) else {
                continue;
            };
            let loss = if size == distinct {
                0.0
            } else {
                crate::kernels::palette_loss(
                    backend,
                    search.values(),
                    palette.colors(),
                    unit,
                    [self.levels.level, self.levels.step_log2],
                )
            };
            if loss + rate < best {
                let map = search.map_counted(backend, &palette);
                let onscreen = (
                    rect.2.min(self.pass.frame.0.saturating_sub(rect.0)),
                    rect.3.min(self.pass.frame.1.saturating_sub(rect.1)),
                );
                let bits = self.pass.syntax.palette_rate_cached(
                    (rect.1 / 4, rect.0 / 4),
                    &palette,
                    map,
                    (rect.2, rect.3),
                    onscreen,
                )?;
                rate = bits.0 as f32;
                best = best.min(loss + rate);
            }
        }
        Ok(best)
    }

    /// The cost of the residual of `rect` at `vector`, or against its neighbours,
    /// with one transform or with none, whichever is lower, and whether the
    /// transform at `vector` keeps nothing of it: then smaller blocks have little
    /// to add. A whole superblock must also be cheap, because its transform can
    /// drop a small area of new text.
    fn residual(
        &mut self,
        rect: LumaRect,
        vector: Option<(&MotionSearch, WholeVector)>,
    ) -> Costed<(f32, bool)> {
        let (lambda, levels) = (self.pass.lambda, self.levels);
        let backend = self.pass.syntax.samples.backend();
        let sums = |values: &[i32], unit| {
            crate::kernels::screen_energy(backend, values, unit, [levels.level, levels.step_log2])
        };
        let price = |coeffs: &[i32], size| sums(coeffs, coefficient_unit(lambda, size));
        let single = vector.map(|(motion, vector)| (motion, (vector, None)));
        let cost = self.pass.residual_cost(rect, single, price)?;
        let superblock = rect.2.max(rect.3) == MAX_SIDE;
        if cost == 0.0 || (superblock && vector.is_none()) {
            return Ok((cost, vector.is_some()));
        }
        let residual = &self.pass.buffers.residual[..rect.2 * rect.3];
        let [level, energy] = sums(residual, sample_unit(lambda));
        Ok(if superblock {
            (cost, energy <= WHOLE_COST)
        } else {
            (cost.min(level), energy <= cost * 1.001)
        })
    }
}

/// The price of a level when the distortion counts at a share of the lambda.
#[derive(Clone, Copy)]
struct LevelPrice {
    /// The price of a level of one step.
    level: f32,
    /// The log2 of the cost of one quantizer step of error.
    step_log2: f32,
}

impl LevelPrice {
    fn new(lambda_pct: u16) -> Self {
        let weight = 100.0 / f32::from(lambda_pct);
        Self {
            level: LEVEL_COST as f32 + LEVEL_DISTORTION * (weight - 1.0),
            step_log2: STEP_LOG2 + log2(weight),
        }
    }

    #[cfg(test)]
    /// The cost of a coefficient or a sample whose energy costs `energy`: the
    /// energy, or a level of one step and two bits for each doubling, as an
    /// exponential Golomb code has.
    fn cost(self, energy: f32) -> f32 {
        energy.min(self.level + 256.0 * (log2(energy) - self.step_log2).max(0.0))
    }
}

/// The base-2 logarithm from the bits of `value`, at most 0.09 too low.
fn log2(value: f32) -> f32 {
    value.to_bits() as i32 as f32 / 8_388_608.0 - 127.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gop::{frame_tools, plan};
    use crate::headers::FrameFilterParams;
    use crate::intra_frame::IntraFrameCoder;
    use crate::padded_source::Source;
    use crate::preset::SCREEN_PRESETS;
    use crate::{Config, SourceFrame};

    #[test]
    fn palette_loss_is_bit_exact_on_partial_groups() {
        let backend = crate::test_simd_backend();
        for depth in [8, 10] {
            let mask = (1u16 << depth) - 1;
            let mut state = 0x9aca_1373u32;
            let data: [(u32, u16); 80] = core::array::from_fn(|i| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let value = match i % 5 {
                    0 => 0,
                    1 => mask,
                    _ => (state >> 16) as u16 & mask,
                };
                (1 + (state & 1023), value)
            });
            let colors = [0, 1, mask / 4, mask / 2, mask / 2, mask - 2, mask - 1, mask];
            for k in 2..=8 {
                let colors = &colors[..k];
                for n in k..=64 {
                    let offset = (n + k) % 16;
                    let values = &data[offset..][..n];
                    for (scale, unit) in [
                        (INTRA_SCREEN_LAMBDA_PCT, 16_777_216.0 / 373_876.0),
                        (INTER_LAMBDA_PCT, 65536.0 / 217.0),
                        (100, 1.0 / 256.0),
                    ] {
                        let price = LevelPrice::new(scale);
                        let expected: f32 = values
                            .iter()
                            .map(|&(count, value)| {
                                let distance = f32::from(crate::palette::nearest(colors, value).1);
                                count as f32 * price.cost(distance * distance * unit)
                            })
                            .sum();
                        let actual = crate::kernels::palette_loss(
                            backend,
                            values,
                            colors,
                            unit,
                            [price.level, price.step_log2],
                        );
                        assert_eq!(actual.to_bits(), expected.to_bits(), "{depth} {k} {n}");
                    }
                }
            }
        }
    }

    #[test]
    fn level_prices_preserve_the_order_of_each_sum() {
        let backend = crate::test_simd_backend();
        let mut state = 0xa79d_13c5u32;
        let mut data = vec![0i32; 4096 + 16];
        for depth in [8, 10] {
            let max = (1 << depth) - 1;
            for pattern in 0..5 {
                for (i, v) in data.iter_mut().enumerate() {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    *v = match pattern {
                        0 => 0,
                        1 => max,
                        2 => {
                            if i % 2 == 0 {
                                max
                            } else {
                                -max
                            }
                        }
                        3 => (state as i32) % (max + 1),
                        _ => state as i32 >> 12,
                    };
                }
                for scale in [INTRA_SCREEN_LAMBDA_PCT, INTER_LAMBDA_PCT, 100] {
                    let price = LevelPrice::new(scale);
                    for (n, offset) in [
                        (8, 0),
                        (16, 7),
                        (24, 9),
                        (32, 1),
                        (48, 4),
                        (64, 3),
                        (72, 12),
                        (80, 15),
                        (128, 8),
                        (256, 0),
                        (512, 11),
                        (1024, 5),
                        (2048, 13),
                        (4096, 2),
                    ] {
                        let values = &data[offset..offset + n];
                        for unit in [
                            1.0 / 256.0,
                            65536.0 / 217.0,
                            16_777_216.0 / 373_876.0,
                            16_777_216.0,
                        ] {
                            let mut sums = [[0.0f32; 8]; 2];
                            for (i, &value) in values.iter().enumerate() {
                                let energy = value as f32 * value as f32 * unit;
                                sums[0][i % 8] += price.cost(energy);
                                sums[1][i % 8] += energy;
                            }
                            let expected = sums.map(|lanes| lanes.iter().sum::<f32>().to_bits());
                            assert_eq!(
                                crate::kernels::screen_energy(
                                    backend,
                                    values,
                                    unit,
                                    [price.level, price.step_log2]
                                )
                                .map(f32::to_bits),
                                expected,
                                "{depth} {pattern} {scale} {n} {unit}"
                            );
                        }
                    }
                }
            }
        }
    }

    const SIDE: usize = 64;
    const WIDTH: usize = 2 * SIDE;

    /// The luma leaves, the luma copies, and the palettes of both superblocks of
    /// a key frame of `luma` with flat chroma.
    fn leaves(luma: impl Fn(usize, usize) -> u16) -> [[usize; 3]; 2] {
        let config = Config::new(WIDTH as u32, SIDE as u32);
        let samples = (0..WIDTH * SIDE).map(|i| luma(i % WIDTH, i / WIDTH));
        let chroma = vec![128; WIDTH * SIDE / 4];
        let source =
            SourceFrame::new(&config, 0, [samples.collect(), chroma.clone(), chroma]).unwrap();
        let coder = IntraFrameCoder::with_preset(&config, &SCREEN_PRESETS[9]).unwrap();
        let presets = (&SCREEN_PRESETS[9], PresetContext::default());
        let core = plan(0, config.keyint)
            .header(
                &coder.sequence,
                &coder.state.references,
                100,
                &FrameFilterParams::default(),
                frame_tools(presets, &coder.tiles, 100),
            )
            .unwrap();
        let mut writer =
            KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
        let padded = Source::for_tile(&source, config.chroma, writer.syntax());
        writer.syntax_mut().samples.set_source(&padded).unwrap();
        let lambda = Lambda::from_qindex(100, config.bit_depth).unwrap();
        let copies = BvSearch::of_source(&padded, SIDE);
        let mut residual = SourceResidualCoder::new(
            padded.subsampling(),
            100,
            config.bit_depth,
            presets.0,
            lambda,
        );
        residual.intrabc = Some(&copies);
        core::array::from_fn(|_| {
            let tree = writer
                .search_superblock(|syntax, root| {
                    let presets = (presets.0, lambda);
                    two_pass_partition(syntax, &mut residual, presets, (None, &[]), (root, None))
                })
                .unwrap();
            let decision = SuperblockDecision {
                tree,
                segment: None,
                bru_mode: None,
            };
            writer.write_superblock(&decision, &mut residual).unwrap();
            let PartitionTree::Sdp { luma, .. } = decision.tree else {
                panic!("a key frame has separate trees");
            };
            [
                luma.count_leaves(&|_| true),
                luma.count_leaves(&|leaf| leaf.intrabc_modes().is_some()),
                luma.count_leaves(&|leaf| leaf.intra_modes().palette.is_some()),
            ]
        })
    }

    fn text(x: usize, y: usize) -> u16 {
        let (x, y) = (x / 2, y / 2);
        if (x * x * 7 + y * y * 13 + x * y * 5) % 11 < 5 {
            30
        } else {
            220
        }
    }

    /// Text of two values takes copies and palettes, and two copies of half a
    /// superblock when the whole superblock repeats. A flat area is one leaf, and a gradient has no palette.
    #[test]
    fn content_gives_the_partitions_of_a_screen_key_frame() {
        let [new, repeated] = leaves(|x, y| text(x % SIDE, y));
        assert!(new[2] > 0 && 2 * (new[1] + new[2]) > new[0], "{new:?}");
        assert_eq!(repeated, [2, 2, 0]);
        assert_eq!(leaves(|_, _| 90), [[1, 0, 0]; 2]);
        for gradient in leaves(|x, y| 40 + (x + y) as u16 / 2) {
            assert!(gradient[0] <= 4 && gradient[2] == 0, "{gradient:?}");
        }
    }

    /// Text that appears in a flat superblock of a still page keeps its samples:
    /// the transform of a whole superblock drops it to about 24 dB.
    #[test]
    fn new_text_in_a_still_superblock_keeps_its_samples() {
        const APPEARS: usize = 5;
        let block = |i: usize| (24..40).contains(&(i % WIDTH)) && (16..32).contains(&(i / WIDTH));
        let luma = |frame: usize| -> Vec<u16> {
            let sample = |i: usize| {
                let (x, y) = (i % WIDTH, i / WIDTH);
                let drawn = x >= SIDE || y >= SIDE || (frame >= APPEARS && block(i));
                if drawn { text(x, y) } else { 220 }
            };
            (0..2 * WIDTH * SIDE).map(sample).collect()
        };
        for preset in [8, 9] {
            let mut config = Config::new(WIDTH as u32, 2 * SIDE as u32);
            config.preset = crate::Preset::new(preset).unwrap();
            config.rate_control = crate::RateControlMode::ConstantQp { qp: 150 };
            let chroma = vec![128; WIDTH * SIDE / 2];
            let frames = (0..APPEARS + 4).map(|frame| {
                let planes = [luma(frame), chroma.clone(), chroma.clone()];
                SourceFrame::new(&config, frame as u64, planes).unwrap()
            });
            let (_, recons) = crate::test_support::encode_base_layer(&config, frames);
            for (frame, recon) in recons.iter().enumerate().skip(APPEARS) {
                let pairs = luma(frame).into_iter().zip(recon).enumerate();
                let error: u64 = pairs
                    .filter(|&(i, _)| block(i))
                    .map(|(_, (source, &coded))| u64::from(source.abs_diff(coded.into())).pow(2))
                    .sum();
                assert!(error / 256 < 7, "preset {preset} frame {frame}: {error}");
            }
        }
    }

    /// A page that scrolls by steps that vary keeps its text. No neighbour has the
    /// vector of a frame then, so a leaf only finds it in the reference that its
    /// partition was chosen for. Without it whole blocks of text are lost.
    #[test]
    fn a_page_that_scrolls_by_varying_steps_keeps_its_text() {
        const STEPS: [usize; 16] = [7, 33, 12, 38, 3, 26, 19, 31, 5, 22, 37, 14, 28, 9, 35, 17];
        let hash = |x: usize, y: usize| {
            let seed = (x as u32 * 37 + y as u32 * 1013 + 1).wrapping_mul(2_654_435_761);
            (seed ^ seed >> 15).wrapping_mul(2_654_435_761) >> 8
        };
        let page = |scroll: usize| -> Vec<u16> {
            let sample = |i: usize| {
                let (x, y) = (i % WIDTH, i / WIDTH + scroll);
                let dot = hash(x / 8, y / 14) >> (y % 14 / 2 * 3 + x % 8 / 2) & 1;
                if y % 14 < 8 && x % 8 < 6 && dot == 1 {
                    20
                } else {
                    235
                }
            };
            (0..WIDTH * WIDTH).map(sample).collect()
        };
        let pages = (0..=STEPS.len()).map(|frame| page(STEPS[..frame].iter().sum()));
        let pages: Vec<_> = pages.collect();
        for preset in [8, 9] {
            let mut config = Config::new(WIDTH as u32, WIDTH as u32);
            config.preset = crate::Preset::new(preset).unwrap();
            config.rate_control = crate::RateControlMode::ConstantQp { qp: 100 };
            let chroma = vec![128; WIDTH * WIDTH / 4];
            let frames = pages.iter().enumerate().map(|(frame, luma)| {
                let planes = [luma.clone(), chroma.clone(), chroma.clone()];
                SourceFrame::new(&config, frame as u64, planes).unwrap()
            });
            let (_, recons) = crate::test_support::encode_layers(&config, frames);
            assert_eq!(recons.len(), pages.len());
            for (&(frame, _), recon) in &recons {
                let mut errors = [0u64; 64];
                for (i, (&source, &coded)) in pages[frame as usize].iter().zip(recon).enumerate() {
                    let block = i / WIDTH / 16 * 8 + i % WIDTH / 16;
                    errors[block] += u64::from(source.abs_diff(coded.into())).pow(2);
                }
                let worst = errors.iter().max().unwrap() / 256;
                assert!(worst < 100, "preset {preset} frame {frame}: {worst}");
            }
        }
    }

    /// The single pass of preset 10 codes the same halves, so text costs about
    /// as much as with the trials of preset 9.
    #[test]
    fn a_single_pass_codes_text_at_the_rate_of_a_search() {
        let [searched, single_pass] = [9, 10].map(|preset| {
            let config = Config::new(WIDTH as u32, SIDE as u32);
            let luma = (0..WIDTH * SIDE).map(|i| text(i % WIDTH, i / WIDTH));
            let chroma = vec![128; WIDTH * SIDE / 4];
            let source =
                SourceFrame::new(&config, 0, [luma.collect(), chroma.clone(), chroma]).unwrap();
            let mut coder = IntraFrameCoder::with_preset(&config, &SCREEN_PRESETS[preset]).unwrap();
            let coded = coder.encode_frame(&source, &plan(0, config.keyint), 100);
            coded.unwrap().temporal_unit.len()
        });
        assert!(4 * single_pass <= 5 * searched, "{single_pass} {searched}");
    }

    #[test]
    fn screen_tree_slots_and_large_intra_split_follow_av2() {
        let mut tree = ScreenTree {
            origin: (256, 0),
            sb_side: 256,
            nodes: vec![None; 16 * 1024 + 25],
        };
        let top_rects = [
            (256, 0, 256, 256),
            (256, 0, 256, 128),
            (256, 128, 256, 128),
            (256, 0, 128, 256),
            (384, 0, 128, 256),
            (256, 0, 128, 128),
            (384, 0, 128, 128),
            (256, 128, 128, 128),
            (384, 128, 128, 128),
            (256, 0, 128, 64),
            (384, 0, 128, 64),
            (256, 64, 128, 64),
            (384, 64, 128, 64),
            (256, 128, 128, 64),
            (384, 128, 128, 64),
            (256, 192, 128, 64),
            (384, 192, 128, 64),
            (256, 0, 64, 128),
            (320, 0, 64, 128),
            (384, 0, 64, 128),
            (448, 0, 64, 128),
            (256, 128, 64, 128),
            (320, 128, 64, 128),
            (384, 128, 64, 128),
            (448, 128, 64, 128),
        ];
        let mut slots: Vec<usize> = top_rects
            .iter()
            .map(|&rect| tree.slot(rect).unwrap())
            .collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), 25);
        tree.set_node(
            (384, 64, 64, 64),
            Node {
                cost: 12.0,
                partition: Partition::Horz,
                reference: 1,
            },
        );
        assert_eq!(tree.reference((384, 64, 64, 64)), 0);

        let mut cfg = Config::new(128, 128);
        cfg.content_class = crate::config::ContentClass::Screen;
        let preset = PresetParams {
            max_block_log2: 8,
            sb256_min_height: 64,
            ..SCREEN_PRESETS[8]
        };
        let luma = (0..128 * 128).map(|i| text(i % 128, i / 128)).collect();
        let chroma = vec![128; 64 * 64];
        let source = SourceFrame::new(&cfg, 0, [luma, chroma.clone(), chroma]).unwrap();
        let mut coder = IntraFrameCoder::with_preset(&cfg, &preset).unwrap();
        let coded = coder
            .encode_frame(&source, &plan(0, cfg.keyint), 100)
            .unwrap();
        let decoded = crate::test_support::decode(&coded.temporal_unit);
        assert_eq!(decoded.len(), 128 * 128 * 3 / 2);
    }
}
