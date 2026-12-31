// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The moves of the quantizer and the lambda of a frame with the importance of its
//! blocks to later frames and with how visible an error is in them.

use super::{
    BlockLog, MAX_SUPERBLOCK_MOVE, MIN_BLOCK_COMPLEXITY, QINDEX_PER_IMPORTANCE_OCTAVE, quant_of,
    snap_delta_q_grid,
};
use crate::encoder_syntax::PartitionNode;
use crate::intra_frame::SourceResidualCoder;
use crate::preset::PresetParams;
use crate::rd::{Lambda, log2_q8, times_exp2};

/// `(x, y, width, height)` in luma samples.
type Rectangle = (usize, usize, usize, usize);

/// The [`BlockLog`]s of a frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameImportance<'a> {
    pub(crate) logs: &'a [BlockLog],
    /// The blocks per row and per column, and the luma side of a block.
    pub(crate) grid: (usize, usize, usize),
    /// The `tpl_delta_q` strength in percent.
    pub(crate) strength: u8,
    /// The `xpsnr_aq` strength in percent.
    pub(crate) xpsnr_aq: u8,
    pub(crate) is_screen: bool,
    /// Estimated 8-bit quantizer index for high-QP `xpsnr_aq` damping.
    pub(crate) q8: Option<u8>,
}

/// The weighted sums of the logs of some blocks, each with the sum of its weights.
#[derive(Debug, Clone, Copy, Default)]
struct Sums {
    importance: (i64, i64),
    visibility: (i64, i64),
}

impl Sums {
    /// The sums with `block`. It counts once in the visibility, and not at all if it
    /// has none.
    fn with(self, block: BlockLog) -> Self {
        let add = |(sum, weights): (i64, i64), log2: u16, weight: i64| {
            (sum + i64::from(log2) * weight, weights + weight)
        };
        let visible = i64::from(block.visibility > 0);
        Self {
            importance: add(self.importance, block.log2, i64::from(block.weight)),
            visibility: add(self.visibility, block.visibility, visible),
        }
    }

    /// The mean importance and the mean visibility, 0 without weights.
    fn means(self) -> (i32, i32) {
        let mean = |(sum, weights): (i64, i64)| (sum / weights.max(1)) as i32;
        (mean(self.importance), mean(self.visibility))
    }
}

impl FrameImportance<'_> {
    /// The blocks in the `(x, y, width, height)` luma rectangle.
    fn blocks(&self, (x, y, w, h): Rectangle) -> impl Iterator<Item = BlockLog> {
        let (cols, rows, side) = self.grid;
        let (first, end) = (x / side, (x + w).div_ceil(side).min(cols));
        (y / side..(y + h).div_ceil(side).min(rows)).flat_map(move |row| {
            let blocks = self.logs.get(row * cols + first..row * cols + end);
            blocks.unwrap_or_default().iter().copied()
        })
    }

    /// The sums of the blocks in the luma rectangle.
    fn sums(&self, blocks: Rectangle) -> Sums {
        self.blocks(blocks).fold(Sums::default(), Sums::with)
    }

    fn eff_xpsnr_aq(&self) -> u8 {
        if self.is_screen {
            return self.xpsnr_aq;
        }
        match self.q8 {
            Some(q8) if q8 >= 160 => {
                let scale = (280 - i32::from(q8)).clamp(40, 100);
                (i32::from(self.xpsnr_aq) * scale / 100) as u8
            }
            _ => self.xpsnr_aq,
        }
    }

    /// The [`Sums`] of `superblock` for the step that its blocks share. The best one goes
    /// with their mean visibility by coded share, and not by area: a smooth part costs no
    /// bits, so it must not refine the step of a busy one. On a screen all blocks count:
    /// the step also sets the strength of the deblocking (§ 7.17.5), which blurs the sharp
    /// edges of a toolbar that is an exact copy.
    fn superblock_sums(&self, superblock: Rectangle) -> Sums {
        const ONE_LOG2: i32 = 16 << 8;
        const MIDDLE: i32 = 8 << 8;
        if self.is_screen {
            return self.sums(superblock);
        }
        let strength = i32::from(self.eff_xpsnr_aq());
        let mut sums = Sums::default();
        let (mut weighted, mut shares) = (0, 0);
        for block in self.blocks(superblock) {
            sums = sums.with(block);
            if block.visibility > 0 {
                let log2 = i32::from(block.visibility) * strength / 100 - MIDDLE;
                let share = u64::from(block.weight);
                weighted += share * times_exp2(1 << 16, log2.min(ONE_LOG2));
                shares += share;
            }
        }
        if let Some(mean) = weighted.checked_div(shares).filter(|_| strength > 0) {
            let log2 = log2_q8(u32::try_from(mean).unwrap_or(u32::MAX).max(1)) as i32;
            let visibility = (log2 - ONE_LOG2 + MIDDLE) * 100 / strength;
            sums.visibility = (i64::from(visibility), 1);
        }
        sums
    }

    /// The [`Sums::means`] of all blocks.
    fn means(&self) -> (i32, i32) {
        let blocks = self.logs.iter().copied();
        blocks.fold(Sums::default(), Sums::with).means()
    }

    /// The mean visibility of all blocks, 0 without.
    pub(super) fn visibility(&self) -> i32 {
        self.means().1
    }

    /// The lambda move in Q8 octaves of `blocks` inside blocks with the [`Sums::means`]
    /// `outer`, scaled by the strengths: to finer steps with more importance and with more visible errors.
    /// The part of the importance is bounded at [`MAX_SUPERBLOCK_MOVE`].
    fn lambda_log2(&self, blocks: Sums, outer: (i32, i32)) -> i32 {
        const MAX_LOG2: i32 = MAX_SUPERBLOCK_MOVE * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32;
        let above = |(sum, weights): (i64, i64), outer: i32, strength: u8| {
            if weights == 0 {
                return 0;
            }
            ((sum / weights) as i32 - outer) * i32::from(strength) / 100
        };
        let importance = above(blocks.importance, outer.0, self.strength);
        let mut visibility = above(blocks.visibility, outer.1, self.eff_xpsnr_aq());
        if !self.is_screen
            && let Some(q8) = self.q8.filter(|&q8| q8 >= 160)
        {
            let max_drop = (240 - i32::from(q8)).clamp(8, 16);
            let max_log2 = max_drop * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32;
            visibility = visibility.min(max_log2);
        }
        -importance.clamp(-MAX_LOG2, MAX_LOG2) - visibility
    }

    /// The `(qindex offset, lambda log2 Q8)` of each superblock of a
    /// `(sb_cols, sb_rows)` grid of `sb_luma` samples. A superblock moves by
    /// the weighted mean of its blocks less that of the frame, so that the
    /// frame keeps its `lambda` on average.
    pub(crate) fn superblock_quant(
        &self,
        (sb_cols, sb_rows, sb_luma): (usize, usize, usize),
    ) -> Vec<(i16, i16)> {
        let frame = self.means();
        (0..sb_rows * sb_cols)
            .map(|i| (i % sb_cols * sb_luma, i / sb_cols * sb_luma))
            .map(|(x, y)| self.superblock_sums((x, y, sb_luma, sb_luma)))
            .map(|superblock| quant_of(self.lambda_log2(superblock, frame)))
            .collect()
    }

    /// The complexity of the frame when each block, with its part in `costs`, codes at
    /// its own `xpsnr_aq` step: most bits are in the busy blocks, which get the coarser
    /// steps. Its bits go with one over the step, or over the root of it on a screen,
    /// like the rate model of the frame; those of its modes do not move.
    pub(crate) fn moved_complexity(&self, costs: &[u32]) -> u64 {
        let halvings = if self.is_screen { 4 } else { 2 };
        let frame = self.means();
        let blocks = costs.iter().zip(self.logs);
        blocks
            .map(|(&cost, &block)| {
                let block = Sums::default().with(block);
                let (_, lambda_log2) = quant_of(self.lambda_log2(block, frame));
                let residual = u64::from(cost.saturating_sub(MIN_BLOCK_COMPLEXITY));
                u64::from(cost) - residual
                    + times_exp2(residual, -i32::from(lambda_log2) / halvings)
            })
            .sum()
    }
}

/// The importance of the blocks of a superblock that codes at `lambda`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SuperblockImportance<'a> {
    frame: FrameImportance<'a>,
    frame_visibility: i32,
    /// The [`Sums::means`] of the superblock.
    superblock: (i32, i32),
    lambda: Lambda,
    seg_lambda_log2: i32,
}

impl<'a> SuperblockImportance<'a> {
    pub(crate) fn new(frame: FrameImportance<'a>, lambda: Lambda) -> Self {
        Self {
            frame_visibility: frame.visibility(),
            frame,
            superblock: (0, 0),
            lambda,
            seg_lambda_log2: 0,
        }
    }

    /// Moves to the `superblock` luma rectangle, which codes at `lambda`.
    pub(crate) fn start(&mut self, superblock: Rectangle, lambda: Lambda) {
        self.superblock = self.frame.superblock_sums(superblock).means();
        self.lambda = lambda;
        self.seg_lambda_log2 = 0;
    }

    /// Anchors visibility relative to the frame mean and subtracts the segment's
    /// `ALT_Q` lambda offset so [`Self::leaf_lambda`] avoids double-counting it.
    pub(crate) fn set_segment_lambda_log2(&mut self, seg_lambda_log2: i32) {
        self.seg_lambda_log2 = seg_lambda_log2;
        self.superblock.1 = self.frame_visibility;
    }

    /// The lambda of the leaf at the luma rectangle `leaf`: it moves with its
    /// blocks around the superblock as the superblock does around the frame.
    pub(crate) fn leaf_lambda(&self, leaf: Rectangle) -> Lambda {
        let blocks = self.frame.sums(leaf);
        self.lambda
            .scaled(self.frame.lambda_log2(blocks, self.superblock) - self.seg_lambda_log2)
    }
}

impl SourceResidualCoder<'_> {
    /// Starts the superblock of `side` luma samples at `root`, which codes at
    /// `qindex` and `lambda`.
    pub(crate) fn start_superblock(
        &mut self,
        (root, side): (PartitionNode, usize),
        (qindex, lambda): (u32, Lambda),
    ) {
        self.set_quantizer(qindex, lambda);
        if let Some(importance) = &mut self.importance {
            if self.preset.psnr_aq > 0 && self.preset.xpsnr_aq == 0 {
                importance.frame.xpsnr_aq = 0;
                importance.frame.q8 = None;
            } else {
                importance.frame.q8 =
                    Some(crate::rd::qindex_8bit(qindex, self.bit_depth).min(255) as u8);
            }
            importance.start((root.col4() * 4, root.row4() * 4, side, side), lambda);
        }
    }

    /// Records the active segment's `ALT_Q` lambda offset on [`Self::importance`].
    pub(crate) fn set_segment_lambda_log2(&mut self, seg_lambda_log2: i32) {
        if let Some(importance) = &mut self.importance {
            importance.set_segment_lambda_log2(seg_lambda_log2);
        }
    }
}

/// The `(qindex offset, lambda log2 Q8)` of each superblock on the `grid` of
/// [`FrameImportance::superblock_quant`], aligned to the coded steps. In a frame with
/// segments, these take over the moves by visibility. Empty when no superblock moves.
pub(crate) fn superblock_quant(
    importance: Option<FrameImportance<'_>>,
    grid: (usize, usize, usize),
    preset: &PresetParams,
) -> Vec<(i16, i16)> {
    superblock_quant_with_mask(importance, grid, preset, None, &[])
}

/// Like [`superblock_quant`], applying high-QP `xpsnr_aq` damping at `q8` and
/// preserving `CurrentQIndex` across unsplit `SKIP_SEGMENT` superblocks flagged
/// in `skip_mask`.
pub(crate) fn superblock_quant_with_mask(
    importance: Option<FrameImportance<'_>>,
    grid: (usize, usize, usize),
    preset: &PresetParams,
    q8: Option<u8>,
    skip_mask: &[bool],
) -> Vec<(i16, i16)> {
    let Some(mut importance) = importance else {
        return Vec::new();
    };
    let psnr_aq_only = preset.psnr_aq > 0 && preset.xpsnr_aq == 0;
    if psnr_aq_only {
        importance.q8 = None;
    } else if let Some(q8) = q8 {
        importance.q8 = Some(q8);
    }
    if preset.segmentation > 0 {
        importance.xpsnr_aq = 0;
    }
    let mut quant = importance.superblock_quant(grid);
    if psnr_aq_only && importance.xpsnr_aq > 0 {
        let tpl_only = FrameImportance {
            xpsnr_aq: 0,
            ..importance
        };
        for (q, (_, tpl_lambda)) in quant.iter_mut().zip(tpl_only.superblock_quant(grid)) {
            q.1 = tpl_lambda;
        }
    }
    snap_delta_q_grid(
        &mut quant,
        preset.delta_q_res,
        importance.xpsnr_aq > 0 || psnr_aq_only,
        skip_mask,
    );
    if quant.iter().all(|&moves| moves == (0, 0)) {
        quant.clear();
    }
    quant
}

#[cfg(test)]
mod tests {
    use splot_recon::BitDepth;

    use super::*;
    use crate::rd::{Bits, RdCost};

    /// A superblock whose blocks later frames predict from gets a lower qindex
    /// and lambda than one that nothing predicts from. The moves average to
    /// zero, follow the strength and stay in bounds.
    #[test]
    fn superblocks_follow_the_importance_of_their_blocks() {
        let quant = |logs: [u16; 6], weights: [u16; 6], strength| {
            let logs: Vec<BlockLog> = logs
                .into_iter()
                .zip(weights)
                .map(|(log2, weight)| BlockLog {
                    log2,
                    weight,
                    visibility: 0,
                })
                .collect();
            let grid = (3, 2, 16);
            let frame = FrameImportance {
                logs: &logs,
                grid,
                strength,
                xpsnr_aq: 0,
                is_screen: false,
                q8: None,
            };
            frame.superblock_quant((2, 1, 32))
        };
        let (logs, even) = ([768, 0, 256, 256, 0, 256], [1, 1, 2, 1, 1, 2]);
        assert_eq!(quant(logs, even, 100), [(0, 0); 2]);
        let logs = [768, 0, 0, 256, 0, 0];
        assert_eq!(quant(logs, even, 100), [(-6, -128), (6, 128)]);
        assert_eq!(quant(logs, even, 50), [(-3, -64), (3, 64)]);
        assert_eq!(quant(logs, even, 0), [(0, 0); 2]);
        let far = quant([4096, 4096, 0, 4096, 4096, 0], even, 100);
        assert_eq!(far, [(-16, -341), (16, 341)]);
        let flat = quant(logs, [1, 1, 62, 1, 1, 62], 100);
        assert_eq!(flat, [(-12, -248), (0, 8)]);
        let empty = FrameImportance {
            logs: &[],
            grid: (0, 0, 16),
            strength: 100,
            xpsnr_aq: 0,
            is_screen: false,
            q8: None,
        };
        assert_eq!(empty.superblock_quant((1, 1, 64)), [(0, 0)]);
    }

    /// The strongest weights put the mean of a superblock at `2^32`, the largest argument of
    /// `log2_q8`: its visibility ends at 12 octaves, where one block reaches the bound.
    #[test]
    fn the_visibility_of_a_superblock_is_bounded_at_the_strongest_weights() {
        let logs = [3072, 3584, 4095, 3072].map(|visibility| BlockLog {
            log2: 0,
            weight: 1,
            visibility,
        });
        let frame = FrameImportance {
            logs: &logs,
            grid: (2, 2, 16),
            strength: 0,
            xpsnr_aq: 200,
            is_screen: false,
            q8: None,
        };
        assert_eq!(frame.superblock_sums((0, 0, 32, 32)).visibility, (3072, 1));
    }

    /// A smooth block, which costs no bits, does not move the step of the busy blocks in
    /// its superblock, except on a screen, and each leaf keeps the lambda of its own blocks.
    #[test]
    fn the_step_of_a_superblock_follows_the_blocks_that_cost_bits() {
        let block = |visibility, weight| BlockLog {
            log2: 0,
            weight,
            visibility,
        };
        let (busy, smooth) = (block(1024, 256), block(2048, 1));
        let logs = [busy, busy, busy, smooth];
        let on = |is_screen| FrameImportance {
            logs: &logs,
            grid: (4, 1, 16),
            strength: 0,
            xpsnr_aq: 50,
            is_screen,
            q8: None,
        };
        let frame = on(false);
        let mean = frame.means();
        assert_eq!(mean, (0, 1280));
        let screen = on(true).superblock_quant((2, 1, 32));
        assert_eq!(screen, [quant_of(128), quant_of(-128)]);
        let quant = frame.superblock_quant((2, 1, 32));
        assert_eq!(quant[0], quant_of(128));
        assert!((quant[1].1 - 128).abs() <= 6, "{quant:?}");
        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let mut superblock = SuperblockImportance::new(frame, lambda);
        superblock.start((32, 0, 32, 32), lambda.scaled(i32::from(quant[1].1)));
        for (x, log2) in [(32, 128), (48, -384)] {
            let leaf = superblock.leaf_lambda((x, 0, 16, 16));
            let ratio =
                leaf.sse_per_bit_q16() as f64 / lambda.scaled(log2).sse_per_bit_q16() as f64;
            assert!((ratio - 1.0).abs() < 0.02, "{x}: {ratio}");
        }
    }

    /// Visibilities 4 octaves apart move the steps of a busy and a smooth block one
    /// octave up and down. The busy one has most of the bits, so the frame gets smaller.
    #[test]
    fn moved_blocks_cost_bits_at_their_own_step() {
        let moved = |visibility: [u16; 2], xpsnr_aq, costs: [u32; 2], is_screen| {
            let logs = visibility.map(|visibility| BlockLog {
                log2: 0,
                weight: 1,
                visibility,
            });
            let frame = FrameImportance {
                logs: &logs,
                grid: (2, 1, 16),
                strength: 80,
                xpsnr_aq,
                is_screen,
                q8: None,
            };
            frame.moved_complexity(&costs)
        };
        let (busy, smooth) = (512, 1536);
        let costs = [4000, 400].map(|bits| MIN_BLOCK_COMPLEXITY + bits);
        let modes = 2 * u64::from(MIN_BLOCK_COMPLEXITY);
        assert_eq!(moved([busy, smooth], 100, costs, false), modes + 2000 + 800);
        assert_eq!(moved([smooth, busy], 100, costs, false), modes + 8000 + 200);
        assert_eq!(moved([busy, smooth], 100, costs, true), modes + 2828 + 565);
        for (visibility, xpsnr_aq) in [([busy; 2], 100), ([busy, smooth], 0)] {
            assert_eq!(moved(visibility, xpsnr_aq, costs, false), modes + 4400);
        }
        let flat = [MIN_BLOCK_COMPLEXITY; 2];
        assert_eq!(moved([busy, smooth], 100, flat, false), modes);
    }

    /// A leaf that more later blocks predict from codes at a lower lambda than
    /// its superblock, the superblock as one leaf at the same lambda, and the
    /// weighted cost of a leaf keeps the order of its choices.
    #[test]
    fn leaves_follow_the_importance_of_their_blocks() {
        let logs = [512, 0, 0, 0].map(|log2| BlockLog {
            log2,
            weight: 1,
            visibility: 0,
        });
        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let of = |strength, leaf| {
            let frame = FrameImportance {
                logs: &logs,
                grid: (2, 2, 16),
                strength,
                xpsnr_aq: 0,
                is_screen: false,
                q8: None,
            };
            let mut superblock = SuperblockImportance::new(frame, lambda);
            superblock.start((0, 0, 32, 32), lambda);
            superblock.leaf_lambda(leaf)
        };
        assert_eq!(of(100, (0, 0, 32, 32)), lambda);
        assert_eq!(of(0, (0, 0, 16, 16)), lambda);
        assert_eq!(of(100, (0, 0, 16, 16)), lambda.scaled(-341));
        assert_eq!(of(50, (8, 8, 8, 8)), lambda.scaled(-192));
        assert_eq!(of(100, (16, 16, 16, 16)), lambda.scaled(128));

        let own = of(100, (0, 0, 16, 16));
        let cost = |distortion, bits: u64| RdCost {
            distortion,
            rate: Bits(bits << Bits::FRAC_BITS),
        };
        let choices = [cost(90_000, 40), cost(60_000, 150), cost(50_000, 400)];
        let best =
            |cost_of: &dyn Fn(RdCost) -> u128| (0..3).min_by_key(|&i| cost_of(choices[i])).unwrap();
        let weighted = best(&|c| c.weighted(own, lambda).cost(lambda));
        assert_eq!(weighted, best(&|c| c.cost(own)));
        assert_ne!(weighted, best(&|c| c.cost(lambda)));
        assert_eq!(choices[0].weighted(lambda, lambda), choices[0]);
    }
}
