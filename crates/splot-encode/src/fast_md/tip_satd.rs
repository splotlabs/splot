// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The SATD of TIP predictions, kept for each 8x8 unit.

use crate::encoder_syntax::{InterPrediction, IntraTileSyntax, LeafBlock, MotionVector, tx_log2};
use crate::intra_frame::SourceResidualCoder;
use crate::kernels::{BlockDims, kernels};
use crate::mode_decision::codable;

/// The side in samples of the region whose units [`TipSatds`] keeps.
const REGION: usize = 128;
const COLUMNS: usize = REGION / 8;
const UNKNOWN: u32 = u32::MAX;
/// The vectors of a region that [`TipSatds`] keeps in an encode: measured 2 to
/// 10 on average and at most 47 on niklas and park_joy at the presets 2 to 7.
pub(crate) const TIP_VECTORS: usize = 64;

/// The samples of a TIP unit depend on its place, its vector and the unit
/// size, not on the block that holds it, so blocks of all sizes share them.
type UnitMotion = (MotionVector, bool);

/// The SATD of the 8x8 units of one region, for each vector and TIP unit
/// size that predicted them. It belongs to the coder of one frame, so the
/// references, the weight, the filter and the refinement do not change, and
/// the next region clears it.
pub(crate) struct TipSatds {
    limit: usize,
    region: (usize, usize),
    motions: Vec<UnitMotion>,
    units: Vec<[u32; COLUMNS * COLUMNS]>,
}

impl TipSatds {
    /// Keeps at most `limit` vectors, 1 KiB each.
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            limit,
            region: (0, 0),
            motions: Vec::new(),
            units: Vec::new(),
        }
    }

    /// The units of `motion` in the region of the block at `(left, top)`,
    /// `None` for a new motion when the limit is reached.
    fn units(
        &mut self,
        motion: UnitMotion,
        (left, top): (usize, usize),
    ) -> Option<&mut [u32; COLUMNS * COLUMNS]> {
        let region = (left / REGION, top / REGION);
        if self.region != region {
            self.region = region;
            self.motions.clear();
            self.units.clear();
        }
        let kept = self.motions.iter().position(|kept| *kept == motion);
        let at = kept.unwrap_or(self.motions.len());
        if kept.is_none() && at < self.limit {
            self.motions.push(motion);
            self.units.push([UNKNOWN; COLUMNS * COLUMNS]);
        }
        self.units.get_mut(at)
    }
}

/// The index of the unit at `(x, y)` in its region.
const fn unit(x: usize, y: usize) -> usize {
    y / 8 % COLUMNS * COLUMNS + x / 8 % COLUMNS
}

/// The SATD of the TIP prediction `prediction` of `leaf`, whose vector is `mv`.
/// TIP predicts no unit outside the frame, so no block that crosses its edge
/// is kept. The TIP units of a block start at its corner, so only a block on
/// the grid of its unit size has the units of the region. A three-way partition
/// also makes blocks half a unit off that grid.
pub(crate) fn tip_satd(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    (leaf, (left, top, width, height)): (&LeafBlock, (usize, usize, usize, usize)),
    (prediction, mv): (InterPrediction, MotionVector),
) -> crate::tile_writer::Result<Option<u64>> {
    let visible = coder.source.visible_luma()?;
    let units16 = syntax.tip_16x16_units((width, height));
    let kept = width.max(height) <= REGION
        && (left | top).is_multiple_of(if units16 { 16 } else { 8 })
        && left + width <= visible.0.next_multiple_of(8)
        && top + height <= visible.1.next_multiple_of(8);
    let motion = (mv, units16);
    let mut units = if kept {
        coder.tip_satds.units(motion, (left, top))
    } else {
        None
    };
    if let Some(units) = &units {
        let sum = (top..top + height)
            .step_by(8)
            .flat_map(|y| (left..left + width).step_by(8).map(move |x| unit(x, y)))
            .try_fold(0, |sum, at| {
                (units[at] != UNKNOWN).then(|| sum + u64::from(units[at]))
            });
        if sum.is_some() {
            return Ok(sum);
        }
    }
    let predicted = syntax.luma_prediction(leaf, prediction);
    let Some(blocks) = codable(predicted.map_err(Into::into))? else {
        return Ok(None);
    };
    let mut sum = 0;
    for tx in &blocks {
        let Some(units) = &mut units else {
            sum += syntax.samples.block_satd(tx)?;
            continue;
        };
        let samples = syntax.samples.copy(tx)?;
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (source, stride) = coder.source.at(tx);
        for y in (0..1 << log2_h).step_by(8) {
            for x in (0..1 << log2_w).step_by(8) {
                let satd = kernels().satd(
                    &source[y * stride + x..],
                    stride,
                    &samples[(y << log2_w) + x..],
                    1 << log2_w,
                    BlockDims::SQUARE_8,
                );
                sum += satd;
                units[unit(tx.x + x, tx.y + y)] = satd as u32;
            }
        }
    }
    Ok(Some(sum))
}
