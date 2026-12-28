// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The moves of the quantizer and the lambda of a frame with the importance of its
//! blocks to later frames and with how visible an error is in them.

use super::{
    BlockLog, MAX_SUPERBLOCK_MOVE, MIN_BLOCK_COMPLEXITY, QINDEX_PER_IMPORTANCE_OCTAVE, quant_of,
    snap_delta_q_grid, ssim_lambda_log2,
};
use crate::encoder_syntax::PartitionNode;
use crate::frame::SourceFrame;
use crate::intra_frame::SourceResidualCoder;
use crate::preset::PresetParams;
use crate::rd::{Lambda, times_exp2};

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
}

/// The weighted sums of the logs of some blocks, each with the sum of its weights.
#[derive(Debug, Clone, Copy, Default)]
struct Sums {
    importance: (i64, i64),
    visibility: (i64, i64),
}

impl FrameImportance<'_> {
    /// The sums of the blocks in the `(x, y, width, height)` luma rectangle. Each block
    /// counts once in the visibility, and not at all if it has none.
    fn sums(&self, (x, y, w, h): Rectangle) -> Sums {
        let (cols, rows, side) = self.grid;
        (y / side..(y + h).div_ceil(side).min(rows))
            .flat_map(|r| (x / side..(x + w).div_ceil(side).min(cols)).map(move |c| r * cols + c))
            .filter_map(|i| self.logs.get(i))
            .fold(Sums::default(), |sums, block| {
                let add = |(sum, weights): (i64, i64), log2: u16, weight: i64| {
                    (sum + i64::from(log2) * weight, weights + weight)
                };
                let weight = i64::from(block.weight);
                let visible = i64::from(block.visibility > 0);
                Sums {
                    importance: add(sums.importance, block.log2, weight),
                    visibility: add(sums.visibility, block.visibility, visible),
                }
            })
    }

    /// The lambda move in Q8 octaves of `blocks` inside `outer` blocks, scaled by the
    /// strengths: to finer steps with more importance and with more visible errors.
    /// The part of the importance is bounded at [`MAX_SUPERBLOCK_MOVE`].
    fn lambda_log2(&self, blocks: Sums, outer: Sums) -> i32 {
        const MAX_LOG2: i32 = MAX_SUPERBLOCK_MOVE * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32;
        let above = |blocks: (i64, i64), outer: (i64, i64), strength: u8| {
            let mean = |(sum, weights): (i64, i64)| (sum / weights.max(1)) as i32;
            if blocks.1 == 0 {
                return 0;
            }
            (mean(blocks) - mean(outer)) * i32::from(strength) / 100
        };
        let importance = above(blocks.importance, outer.importance, self.strength);
        let visibility = above(blocks.visibility, outer.visibility, self.xpsnr_aq);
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
        let (width, height) = (self.grid.0 * self.grid.2, self.grid.1 * self.grid.2);
        let frame = self.sums((0, 0, width, height));
        (0..sb_rows * sb_cols)
            .map(|i| (i % sb_cols * sb_luma, i / sb_cols * sb_luma))
            .map(|(x, y)| self.sums((x, y, sb_luma, sb_luma)))
            .map(|superblock| quant_of(self.lambda_log2(superblock, frame)))
            .collect()
    }

    /// The complexity of the frame when each block, with its part in `costs`, codes at
    /// its own `xpsnr_aq` step: most bits are in the busy blocks, which get the coarser
    /// steps. Its bits go with one over the step, or over the root of it in `is_screen`
    /// content, like the rate model of the frame; those of its modes do not move.
    pub(crate) fn moved_complexity(&self, costs: &[u32], is_screen: bool) -> u64 {
        let halvings = if is_screen { 4 } else { 2 };
        let blocks = costs.iter().zip(self.superblock_quant(self.grid));
        blocks
            .map(|(&cost, (_, lambda_log2))| {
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
    superblock: Sums,
    lambda: Lambda,
}

impl<'a> SuperblockImportance<'a> {
    pub(crate) fn new(frame: FrameImportance<'a>, lambda: Lambda) -> Self {
        Self {
            frame,
            superblock: Sums::default(),
            lambda,
        }
    }

    /// Moves to the `superblock` luma rectangle, which codes at `lambda`.
    pub(crate) fn start(&mut self, superblock: Rectangle, lambda: Lambda) {
        (self.superblock, self.lambda) = (self.frame.sums(superblock), lambda);
    }

    /// The lambda of the leaf at the luma rectangle `leaf`: it moves with its
    /// blocks around the superblock as the superblock does around the frame.
    pub(crate) fn leaf_lambda(&self, leaf: Rectangle) -> Lambda {
        let blocks = self.frame.sums(leaf);
        self.lambda
            .scaled(self.frame.lambda_log2(blocks, self.superblock))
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
            importance.start((root.col4() * 4, root.row4() * 4, side, side), lambda);
        }
    }
}

/// The `(qindex offset, lambda log2 Q8)` of each superblock of `src`, a frame at
/// `qindex`, on the `grid` of [`FrameImportance::superblock_quant`]: the moves by
/// `importance` and [`PresetParams::ssim_aq`], aligned to the coded steps. In a frame
/// with segments, these take over the moves by activity and by visibility.
/// Empty when no superblock moves its qindex.
pub(crate) fn superblock_quant(
    backend: splot_core::simd::SimdBackend,
    mut importance: Option<FrameImportance<'_>>,
    (src, qindex): (&SourceFrame, u16),
    grid: (usize, usize, usize),
    preset: &PresetParams,
) -> Vec<(i16, i16)> {
    let use_ssim_aq = preset.ssim_aq > 0 && preset.segmentation == 0;
    if importance.is_none() && !use_ssim_aq {
        return Vec::new();
    }
    if preset.segmentation > 0
        && let Some(importance) = &mut importance
    {
        importance.xpsnr_aq = 0;
    }
    let mut quant = importance.map_or_else(
        || vec![(0, 0); grid.0 * grid.1],
        |importance| importance.superblock_quant(grid),
    );
    if use_ssim_aq {
        let moves = ssim_lambda_log2(backend, src, grid, preset.ssim_aq, Some(qindex));
        for (sb_quant, lambda_log2) in quant.iter_mut().zip(moves) {
            *sb_quant = quant_of(i32::from(sb_quant.1) + lambda_log2);
        }
    }
    if snap_delta_q_grid(&mut quant, preset.delta_q_res) {
        quant
    } else {
        Vec::new()
    }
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
        };
        assert_eq!(empty.superblock_quant((1, 1, 64)), [(0, 0)]);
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
            };
            frame.moved_complexity(&costs, is_screen)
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
