// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The moves of the quantizer and the lambda of a key or base frame with the
//! importance of its blocks to later frames.

use super::{
    BlockLog, MAX_SUPERBLOCK_MOVE, QINDEX_PER_IMPORTANCE_OCTAVE, quant_of, snap_delta_q_grid,
    ssim_lambda_log2,
};
use crate::encoder_syntax::PartitionNode;
use crate::frame::SourceFrame;
use crate::gop::GopFrame;
use crate::intra_frame::SourceResidualCoder;
use crate::preset::PresetParams;
use crate::rd::Lambda;
use crate::xpsnr::Activity;

/// `(x, y, width, height)` in luma samples.
type Rectangle = (usize, usize, usize, usize);

/// The activity of `source` and the strength of [`PresetParams::xpsnr_aq`] in a
/// frame that uses the weights: a key or base frame that has them. Later frames
/// keep the quality of those.
pub(crate) fn source_weights<'a>(
    preset: &PresetParams,
    plan: &GopFrame,
    source: &'a SourceFrame,
) -> Option<(&'a Activity, i32)> {
    let activity = source.activity.as_ref()?;
    (preset.xpsnr_aq > 0 && plan.layer == 0 && activity.has_weights())
        .then_some((activity, i32::from(preset.xpsnr_aq)))
}

/// The [`BlockLog`]s of a frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameImportance<'a> {
    pub(crate) logs: &'a [BlockLog],
    /// The blocks per row and per column, and the luma side of a block.
    pub(crate) grid: (usize, usize, usize),
    /// The `tpl_delta_q` strength in percent.
    pub(crate) strength: u8,
    /// How visible an error is in each block of the source, and the `xpsnr_aq`
    /// strength in percent.
    pub(crate) source: Option<(&'a Activity, i32)>,
}

impl FrameImportance<'_> {
    /// The weighted sum of the logs of the blocks in the `(x, y, width,
    /// height)` luma rectangle and their weight.
    fn sum(&self, (x, y, w, h): Rectangle) -> (i64, i64) {
        let (cols, rows, side) = self.grid;
        (y / side..(y + h).div_ceil(side).min(rows))
            .flat_map(|r| (x / side..(x + w).div_ceil(side).min(cols)).map(move |c| r * cols + c))
            .filter_map(|i| self.logs.get(i))
            .map(|b| (i64::from(b.log2) * i64::from(b.weight), i64::from(b.weight)))
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }

    /// The lambda move in Q8 octaves of blocks with the `sum` inside blocks
    /// with the `outer` sum, scaled by the strength and bounded at
    /// [`MAX_SUPERBLOCK_MOVE`].
    fn lambda_log2(&self, sum: (i64, i64), outer: (i64, i64)) -> i32 {
        const MAX_LOG2: i32 = MAX_SUPERBLOCK_MOVE * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32;
        let mean = |(sum, weight): (i64, i64)| (sum / weight.max(1)) as i32;
        let above = if sum.1 == 0 {
            0
        } else {
            mean(sum) - mean(outer)
        };
        (-above * i32::from(self.strength) / 100).clamp(-MAX_LOG2, MAX_LOG2)
    }

    /// The lambda move in Q8 octaves of the `inner` luma rectangle inside the
    /// `outer` one with the source: an error that is more visible takes a
    /// smaller lambda.
    fn source_log2(&self, inner: Rectangle, outer: Rectangle) -> i32 {
        self.source.map_or(0, |(source, strength)| {
            let above = source.log2(inner).zip(source.log2(outer));
            above.map_or(0, |(inner, outer)| (outer - inner) * strength / 100)
        })
    }

    /// The `(qindex offset, lambda log2 Q8)` of each superblock of a
    /// `(sb_cols, sb_rows)` grid of `sb_luma` samples. A superblock moves by
    /// the weighted mean of its blocks less that of the frame, so that the
    /// frame keeps its `lambda` on average.
    pub(crate) fn superblock_quant(
        &self,
        (sb_cols, sb_rows, sb_luma): (usize, usize, usize),
    ) -> Vec<(i16, i16)> {
        let sums: Vec<_> = (0..sb_rows * sb_cols)
            .map(|i| (i % sb_cols * sb_luma, i / sb_cols * sb_luma))
            .map(|(x, y)| self.sum((x, y, sb_luma, sb_luma)))
            .collect();
        let frame = sums.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        sums.into_iter()
            .map(|sum| quant_of(self.lambda_log2(sum, frame)))
            .collect()
    }
}

/// The importance of the blocks of a superblock that codes at `lambda`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SuperblockImportance<'a> {
    frame: FrameImportance<'a>,
    sum: (i64, i64),
    superblock: Rectangle,
    lambda: Lambda,
}

impl<'a> SuperblockImportance<'a> {
    pub(crate) const fn new(frame: FrameImportance<'a>, lambda: Lambda) -> Self {
        Self {
            frame,
            sum: (0, 0),
            superblock: (0, 0, 0, 0),
            lambda,
        }
    }

    /// Moves to the `superblock` luma rectangle, which codes at `lambda`.
    pub(crate) fn start(&mut self, superblock: Rectangle, lambda: Lambda) {
        (self.sum, self.lambda) = (self.frame.sum(superblock), lambda);
        self.superblock = superblock;
    }

    /// The lambda of the leaf at the luma rectangle `leaf`: it moves with its
    /// blocks around the superblock as the superblock does around the frame.
    pub(crate) fn leaf_lambda(&self, leaf: Rectangle) -> Lambda {
        let importance = self.frame.lambda_log2(self.frame.sum(leaf), self.sum);
        let source = self.frame.source_log2(leaf, self.superblock);
        self.lambda.scaled(importance + source)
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
/// `importance` and by the activity of `src`, aligned to the coded steps. The
/// activity moves are those of [`PresetParams::xpsnr_aq`], which segments take
/// over in a frame that has them, or else of [`PresetParams::ssim_aq`].
/// Empty when no superblock moves its qindex.
pub(crate) fn superblock_quant(
    backend: splot_core::simd::SimdBackend,
    importance: Option<FrameImportance<'_>>,
    (src, qindex): (&SourceFrame, u16),
    grid: (usize, usize, usize),
    preset: &PresetParams,
) -> Vec<(i16, i16)> {
    if importance.is_none() && preset.ssim_aq == 0 {
        return Vec::new();
    }
    let mut quant = importance.map_or_else(
        || vec![(0, 0); grid.0 * grid.1],
        |importance| importance.superblock_quant(grid),
    );
    let source = importance.and_then(|frame| frame.source);
    let moves = if let Some((source, strength)) = source.filter(|_| preset.segmentation == 0) {
        source.superblock_moves(grid, strength)
    } else if preset.xpsnr_aq == 0 && preset.ssim_aq > 0 {
        ssim_lambda_log2(backend, src, grid, preset.ssim_aq, Some(qindex))
    } else {
        Vec::new()
    };
    for (sb_quant, lambda_log2) in quant.iter_mut().zip(moves) {
        *sb_quant = quant_of(i32::from(sb_quant.1) + lambda_log2);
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
                .map(|(log2, weight)| BlockLog { log2, weight })
                .collect();
            let grid = (3, 2, 16);
            let frame = FrameImportance {
                logs: &logs,
                grid,
                strength,
                source: None,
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
            source: None,
        };
        assert_eq!(empty.superblock_quant((1, 1, 64)), [(0, 0)]);
    }

    /// A leaf that more later blocks predict from codes at a lower lambda than
    /// its superblock, the superblock as one leaf at the same lambda, and the
    /// weighted cost of a leaf keeps the order of its choices.
    #[test]
    fn leaves_follow_the_importance_of_their_blocks() {
        let logs = [512, 0, 0, 0].map(|log2| BlockLog { log2, weight: 1 });
        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let of = |strength, leaf| {
            let frame = FrameImportance {
                logs: &logs,
                grid: (2, 2, 16),
                strength,
                source: None,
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
