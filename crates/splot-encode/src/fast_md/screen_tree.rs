// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The partition of a screen key-frame superblock from a first pass: every block
//! that halves reach costs the least of a transform, an exact copy, and a
//! palette, and the cheapest tree of halves is the partition.

use super::first_pass::{FirstPass, LEVEL_COST, MAX_SIDE, Pass, coefficient_unit, sample_unit};
use super::*;
use crate::encoder_syntax::PALETTE_COLORS;
use crate::intrabc::BvSearch;
use crate::padded_source::PaddedSource;
use crate::palette::nearest;

/// The rate of `NONE` or of one halving in 1/256 bit. This and the next two are
/// means over the 27498 luma leaves of key frames that a search of all halves
/// and quadrants chose, on four clips at three quantizers.
const PARTITION_COST: f32 = 256.0;
/// The rate of an intra leaf without its coefficients.
const INTRA_COST: f32 = 5.8 * 256.0;
/// The rate of an IntraBC leaf that is an exact copy.
const COPY_COST: f32 = 6.3 * 256.0;
/// The literals of the smallest palette: a size-2 palette of 8-bit samples.
const PALETTE_LITERALS: f32 = 15.0 * 256.0;
/// The log2 of the cost of one quantizer step of error, `q^2`, over `lambda =
/// 0.1155 * q^2` per bit.
const STEP_LOG2: f32 = 11.114;
/// The most distinct values of a palette block.
const MAX_VALUES: usize = 64;
/// The longest side of a palette block. A limit of 16 costs 1.6% more bits on
/// one of four screen clips.
const MAX_PALETTE_SIDE: usize = 32;
type Rect = (usize, usize, usize, usize);
type Costed<T> = core::result::Result<T, TileWriterError>;

/// The cheapest tree of one block.
#[derive(Clone, Copy)]
struct Node {
    cost: f32,
    partition: Partition,
}

/// The cheapest luma tree of halves of a 64x64 superblock.
pub(crate) struct ScreenTree {
    origin: (usize, usize),
    /// One slot for each block that halves reach.
    nodes: Vec<Option<Node>>,
}

impl ScreenTree {
    /// The slot of a block: the places of its columns and of its rows in the
    /// binary trees over 64 samples.
    fn slot(&self, (x, y, w, h): Rect) -> usize {
        (MAX_SIDE + y - self.origin.1) / h * 32 + (MAX_SIDE + x - self.origin.0) / w
    }

    /// The partition of the luma tree at `node`.
    pub(crate) fn partition(&self, node: PartitionNode) -> Partition {
        let (w, h) = node.dimensions().unwrap_or((MAX_SIDE, MAX_SIDE));
        let slot = self.slot((node.col4() * 4, node.row4() * 4, w, h));
        let found = self.nodes.get(slot).copied().flatten();
        found.map_or(Partition::None, |found| found.partition)
    }

    /// The tree of the superblock at `root` in an intra frame with screen tools
    /// and `fast_partition` 4; `None` elsewhere.
    pub(crate) fn search(
        buffers: &mut Option<FirstPass>,
        syntax: &mut IntraTileSyntax,
        coder: &SourceResidualCoder<'_>,
        (preset, context): (&PresetParams, PresetContext),
        root: PartitionNode,
    ) -> Costed<Option<Self>> {
        if syntax.inter_frame()
            || coder.lossless
            || !(preset.palette || preset.fsc)
            || preset.fast_partition.at(context) < 4
            || root.dimensions()? != (MAX_SIDE, MAX_SIDE)
        {
            return Ok(None);
        }
        let buffers = buffers.get_or_insert_with(|| FirstPass::new(coder.bit_depth));
        let origin = (root.col4() * 4, root.row4() * 4);
        let mut search = Search {
            pass: Pass::new(buffers, syntax, coder, (preset, context)),
            source: coder.source,
            lambda: coder.lambda,
            syntax,
            copies: coder.intrabc,
            palette: preset.palette,
            tree: ScreenTree {
                origin,
                nodes: vec![None; 1024],
            },
        };
        let rect = (origin.0, origin.1, MAX_SIDE, MAX_SIDE);
        search.luma(rect)?;
        Ok(Some(search.tree))
    }
}

struct Search<'a> {
    pass: Pass<'a>,
    source: &'a PaddedSource,
    lambda: Lambda,
    syntax: &'a mut IntraTileSyntax,
    copies: Option<&'a BvSearch>,
    palette: bool,
    tree: ScreenTree,
}

/// The halves of `(x, y, w, h)` under `partition`.
fn halves((x, y, w, h): Rect, partition: Partition) -> [Rect; 2] {
    match partition {
        Partition::Horz => [(x, y, w, h / 2), (x, y + h / 2, w, h / 2)],
        _ => [(x, y, w / 2, h), (x + w / 2, y, w / 2, h)],
    }
}

impl Search<'_> {
    fn outside(&self, (x, y, ..): Rect) -> bool {
        x >= self.pass.frame.0 || y >= self.pass.frame.1
    }

    /// The cost of the cheapest luma tree of `rect`.
    fn luma(&mut self, rect: Rect) -> Costed<f32> {
        if self.outside(rect) {
            return Ok(0.0);
        }
        let slot = self.tree.slot(rect);
        if let Some(node) = self.tree.nodes[slot] {
            return Ok(node.cost);
        }
        let (x, y, w, h) = rect;
        let fits = x + w <= self.pass.frame.0 && y + h <= self.pass.frame.1;
        let mut best = Node {
            cost: f32::MAX,
            partition: Partition::None,
        };
        if fits && w.max(h) <= self.pass.max_side {
            best.cost = PARTITION_COST + self.leaf(rect)?;
        }
        if best.cost > 4.0 * (PARTITION_COST + INTRA_COST) {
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
        self.tree.nodes[slot] = Some(best);
        Ok(best.cost)
    }

    /// The cost of `rect` as one luma leaf. A 64x64 leaf codes no copy
    /// (§ 5.20.5.3).
    fn leaf(&mut self, rect: Rect) -> Costed<f32> {
        let intra = INTRA_COST + self.residual(rect)?;
        if intra <= COPY_COST {
            return Ok(intra);
        }
        let (syntax, (luma, stride)) = (&*self.syntax, self.pass.source);
        let reach = |mv| syntax.copy_in_reach(rect, mv);
        let copied = |copies: &BvSearch| copies.has_exact_copy((luma, stride), rect, reach);
        let (short, long) = (rect.2.min(rect.3), rect.2.max(rect.3));
        if short < MAX_SIDE && self.copies.is_some_and(copied) {
            return Ok(COPY_COST);
        }
        if !self.palette || short < 8 || long > MAX_PALETTE_SIDE || intra <= PALETTE_LITERALS {
            return Ok(intra);
        }
        self.palette(rect, intra)
    }

    /// The cost of `rect` as a palette leaf, or `limit` when that is lower. A
    /// palette is priced only when it can win at the rate of a smaller one.
    fn palette(&mut self, rect: Rect, limit: f32) -> Costed<f32> {
        let unit = sample_unit(self.lambda);
        let search = &mut self.pass.buffers.palette;
        let distinct = search.count_rect(self.source, rect)?;
        if !(2..=MAX_VALUES).contains(&distinct) {
            return Ok(limit);
        }
        let (mut best, mut rate) = (limit, PALETTE_LITERALS);
        let sizes = [2, 4, PALETTE_COLORS].into_iter();
        for size in sizes.filter(|&size| size < 2 * distinct) {
            let Some(palette) = search.palette(size) else {
                continue;
            };
            let values = search.values().iter();
            let loss: f32 = values
                .map(|&(count, value)| {
                    let distance = f32::from(nearest(palette.colors(), value).1);
                    count as f32 * level_cost(distance * distance * unit)
                })
                .sum();
            if loss + rate < best {
                let map = search.map_counted(&palette);
                let bits = self.syntax.palette_rate(&palette, map, (rect.2, rect.3))?;
                rate = bits.0 as f32;
                best = best.min(loss + rate);
            }
        }
        Ok(best)
    }

    /// The cost of the residual of `rect` with one transform or with none,
    /// whichever is lower.
    fn residual(&mut self, rect: Rect) -> Costed<f32> {
        let price = |coeffs: &[i32], size| level_sums(coeffs, coefficient_unit(self.lambda, size));
        let cost = self.pass.residual_cost(rect, price)?;
        if cost == 0.0 || rect.2.max(rect.3) == MAX_SIDE {
            return Ok(cost);
        }
        let residual = &self.pass.buffers.residual[..rect.2 * rect.3];
        Ok(cost.min(level_sums(residual, sample_unit(self.lambda))[0]))
    }
}

/// The sums over `values` of [`level_cost`] and of the energy, in units of
/// `unit`.
fn level_sums(values: &[i32], unit: f32) -> [f32; 2] {
    let mut sums = [[0.0; 8]; 2];
    for chunk in values.as_chunks::<8>().0 {
        let energy = chunk.map(|value| value as f32 * value as f32 * unit);
        for lane in 0..8 {
            sums[0][lane] += level_cost(energy[lane]);
            sums[1][lane] += energy[lane];
        }
    }
    sums.map(|lanes| lanes.iter().sum())
}

/// The cost of a coefficient or a sample whose energy costs `energy`: the
/// energy, or a level of [`LEVEL_COST`] and two bits for each doubling, as an
/// exponential Golomb code has.
fn level_cost(energy: f32) -> f32 {
    energy.min(LEVEL_COST as f32 + 256.0 * (log2(energy) - STEP_LOG2).max(0.0))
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
    use crate::intra_frame::{IntraFrameCoder, PaddedSource};
    use crate::preset::SCREEN_PRESETS;
    use crate::{Config, SourceFrame};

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
        let padded = PaddedSource::new(&source, config.chroma, WIDTH + SIDE, 2 * SIDE);
        let lambda = Lambda::from_qindex(100, config.bit_depth).unwrap();
        let mut residual =
            SourceResidualCoder::new(&padded, 100, config.bit_depth, presets.0, lambda);
        let (luma, stride, width, height) = padded.luma();
        let copies = BvSearch::new(luma, stride, (width, height), SIDE);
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
                luma.count_leaves(&|leaf| leaf.intrabc.is_some()),
                luma.count_leaves(&|leaf| leaf.modes.palette.is_some()),
            ]
        })
    }

    /// Text of two values takes copies and palettes, and two copies of half a
    /// superblock when the whole superblock repeats. A flat area is one leaf, and a gradient has no palette.
    #[test]
    fn content_gives_the_partitions_of_a_screen_key_frame() {
        let text = |x: usize, y: usize| {
            let (x, y) = (x % SIDE / 2, y / 2);
            if (x * x * 7 + y * y * 13 + x * y * 5) % 11 < 5 {
                30
            } else {
                220
            }
        };
        let [new, repeated] = leaves(text);
        assert!(new[2] > 0 && 2 * (new[1] + new[2]) > new[0], "{new:?}");
        assert_eq!(repeated, [2, 2, 0]);
        assert_eq!(leaves(|_, _| 90), [[1, 0, 0]; 2]);
        for gradient in leaves(|x, y| 40 + (x + y) as u16 / 2) {
            assert!(gradient[0] <= 4 && gradient[2] == 0, "{gradient:?}");
        }
    }
}
