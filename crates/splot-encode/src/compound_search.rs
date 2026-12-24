// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound type search (§ 5.20.7.16, § 5.20.7.6 `cwp_idx`): the two
//! single-reference predictions of a compound survivor are made once, and
//! every `cwp_idx` weight, wedge with both signs and difference-weighted mask
//! with both `mask_type` values is scored in closed form from their
//! per-sample terms ([`crate::kernels::compound`]), the wedges first from sums
//! of these terms in 8x8 cells of the block ([`best_wedge`]). The best of each
//! family that beats `COMPOUND_AVERAGE` goes to the exact trial of the caller.

use std::sync::{Arc, OnceLock};

use crate::encoder_syntax::{EncoderReferences, TransformBlock, tile_count};
use splot_core::headers::frame::{FrameHeaderCore, FrameType};
use splot_core::headers::sequence::SequenceHeader;
use splot_recon::{BitDepth, PixelFormat};

use super::*;
use crate::error::coding;
use crate::frame::SourceFrame;
use crate::gop::{REFINE_ALL, REFINE_NONE, REFINE_SWITCHABLE};
use crate::preset::PresetContext;
use crate::tile_writer::KeyFrameTileWriter;

/// The luma transform blocks of a decoder prediction with their samples.
pub(super) type LumaBlocks = Vec<(TransformBlock, Vec<u16>)>;

#[cfg(test)]
thread_local! {
    /// While `Some`, collects the closed-form average cost and the cost of
    /// the decoder's plain average prediction of each unrefined candidate.
    pub(crate) static TYPED_UNITS: core::cell::RefCell<Option<Vec<(i64, i64)>>> =
        const { core::cell::RefCell::new(None) };
    /// Refined candidates on this thread whose average reference is the
    /// decoder's refined prediction.
    pub(crate) static TYPED_REFINED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Compound types that beat the closed-form average but not the refined
    /// prediction, so the search drops them, on this thread.
    pub(crate) static TYPED_DROPPED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Same-reference `NEW_NEWMV` partner probes on this thread: `[accepted,
    /// rejected_before_rate_gate, rejected_by_rate_margin]`.
    pub(crate) static SAME_REF_PARTNER_STATS: core::cell::Cell<[usize; 3]> =
        const { core::cell::Cell::new([0; 3]) };
    /// Rate-aware compound deduplication replacements on this thread:
    /// `[total_replacements, joint_new_replaced_new_new]`.
    pub(crate) static COMPOUND_DEDUP_REPLACED: core::cell::Cell<[usize; 2]> =
        const { core::cell::Cell::new([0; 2]) };
}

/// `MAX_WEDGE_TYPES`: the `WedgeIndex` values of `Wedge_Angle_Dist_2_Index`
/// (§ 5.20.7.18).
const WEDGE_TYPES: usize = 68;
/// Luma block sides with wedge masks: 8, 16, 32 and 64.
const WEDGE_SIDES: usize = 4;

/// Cells on each side of a block in which the wedge search ranks the masks.
const CELL_SIDE: usize = 8;
const CELLS: usize = CELL_SIDE * CELL_SIDE;

/// The § 7.13.3.27 wedge masks of one block size with `wedge_sign = 0`,
/// `WEDGE_TYPES` row-major masks in each field.
struct WedgeMasks {
    samples: Box<[u8]>,
    /// The mean weight of `samples` in each cell of the block.
    cells: Box<[u8]>,
}

static WEDGE_MASKS: [OnceLock<Option<WedgeMasks>>; WEDGE_SIDES * WEDGE_SIDES] =
    [const { OnceLock::new() }; WEDGE_SIDES * WEDGE_SIDES];

/// The wedge masks of a `width`x`height` luma block, built on first use;
/// `None` for a size without them.
fn wedge_masks((width, height): (usize, usize)) -> Option<&'static WedgeMasks> {
    let side = |n: usize| {
        (n.is_power_of_two() && (8..=64).contains(&n)).then(|| n.trailing_zeros() as usize - 3)
    };
    let slot = side(width)? * WEDGE_SIDES + side(height)?;
    WEDGE_MASKS[slot]
        .get_or_init(|| {
            let area = (width * height / CELLS) as i32;
            let mut samples = Vec::with_capacity(WEDGE_TYPES * width * height);
            let mut cells = Vec::with_capacity(WEDGE_TYPES * CELLS);
            for index in 0..WEDGE_TYPES {
                let rows = splot_recon::wedge_mask_rows(width, height, index, false).ok()?;
                let start = samples.len();
                samples.extend(rows.flatten());
                let mask: Vec<i32> = samples[start..].iter().map(|&m| i32::from(m)).collect();
                let sums = cell_sums((width, height), &mask);
                cells.extend(sums.map(|sum| ((sum + area / 2) / area) as u8));
            }
            Some(WedgeMasks {
                samples: samples.into_boxed_slice(),
                cells: cells.into_boxed_slice(),
            })
        })
        .as_ref()
}

/// The sum of the `width`x`height` samples of `terms` in each cell, at most
/// 64 samples: compound terms fit in `i32`.
fn cell_sums((width, height): (usize, usize), terms: &[i32]) -> [i32; CELLS] {
    let mut sums = [0; CELLS];
    let bands = terms.chunks_exact(width * (height / CELL_SIDE));
    for (cells, band) in sums.chunks_exact_mut(CELL_SIDE).zip(bands) {
        for row in band.chunks_exact(width) {
            for (cell, samples) in cells.iter_mut().zip(row.chunks_exact(width / CELL_SIDE)) {
                *cell += samples.iter().sum::<i32>();
            }
        }
    }
    sums
}

/// The wedge with its sign that costs least by the cell sums of the compound
/// terms `[Σd², Σde, Σee]` and `(de, ee)` of a block, and its exact
/// [`blend_cost`]. In an 8x8 block a cell is a sample, so the choice is exact;
/// in larger ones it keeps about 98% of the squared error that the best of all
/// masks saves. `None` for a block size without wedges.
pub(crate) fn best_wedge(
    size: (usize, usize),
    [dd, sde, see]: [i64; 3],
    (de, ee): (&[i32], &[i32]),
) -> Option<(i64, CompoundType)> {
    let masks = wedge_masks(size)?;
    let (cell_de, cell_ee) = (cell_sums(size, de), cell_sums(size, ee));
    let costs = |moments: [i64; 3]| {
        [
            blend_cost(dd, moments[0], moments[2]),
            inverse_cost(dd, (sde, see), moments),
        ]
    };
    let mut best = (i64::MAX, 0, false);
    for (index, cells) in masks.cells.chunks_exact(CELLS).enumerate() {
        let ranked = costs(kernels().mask_moments(cells, &cell_de, &cell_ee));
        for (cost, sign) in ranked.into_iter().zip([false, true]) {
            if cost < best.0 {
                best = (cost, index, sign);
            }
        }
    }
    let (_, index, sign) = best;
    let mask = masks.samples.chunks_exact(size.0 * size.1).nth(index)?;
    let exact = costs(kernels().mask_moments(mask, de, ee))[usize::from(sign)];
    let index = index as u8;
    Some((exact, CompoundType::Wedge { index, sign }))
}

/// `4096` times the squared error of the blend that gives `p0` the mask
/// `m / 64` and `p1` the rest, from `Σd²` and the mask moments
/// `[Σm·de, Σm²·ee]`.
pub(crate) const fn blend_cost(dd: i64, mde: i64, mmee: i64) -> i64 {
    4096 * dd - 128 * mde + mmee
}

/// [`blend_cost`] of the mask `64 - m`, from the totals `Σde`, `Σee` and
/// the moments `[Σm·de, Σm·ee, Σm²·ee]` of `m`.
pub(crate) const fn inverse_cost(
    dd: i64,
    (sde, see): (i64, i64),
    [mde, mee, mmee]: [i64; 3],
) -> i64 {
    blend_cost(dd, 64 * sde - mde, 4096 * see - 128 * mee + mmee)
}

/// Whether the [`blend_cost`] of a mask can be below `cost`, from the least
/// squared error `floor` of any mask, the last of the compound terms.
pub(crate) const fn mask_can_beat(floor: i64, cost: i64) -> bool {
    4096 * floor < cost
}

/// The reused buffers of [`TrialCoder::typed_variants`]: the source and the
/// two predictions of a block, their per-sample terms and a mask.
#[derive(Default)]
pub(super) struct CompoundScratch {
    source: Vec<u16>,
    p0: Vec<u16>,
    p1: Vec<u16>,
    de: Vec<i32>,
    ee: Vec<i32>,
    mask: Vec<u8>,
}

impl TrialCoder<'_, '_> {
    /// The compound types of the candidate `trial` that beat its
    /// `COMPOUND_AVERAGE` in closed form: the best `cwp_idx` weight, the best
    /// wedge with its sign and the better difference-weighted mask, each
    /// without optical flow or vector refinement, with `4096` times their
    /// squared error; and that of the average. With `opfl_refine_all` the
    /// average of a candidate the decoder refines (`REFINE_ALL`, § 5.18.3.2)
    /// is its refined prediction, so a type must beat that. Under
    /// `REFINE_SWITCHABLE` with `optflow_typed_rank`, `switchable_optflow`
    /// supplies the winning `use_optflow = 1` prediction so a type must beat
    /// the better of it and the plain average.
    pub(super) fn typed_variants(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
        switchable_optflow: Option<&[(TransformBlock, Vec<u16>)]>,
    ) -> Result<(i64, splot_core::tile::InlineVec<(i64, CompoundModes), 3>)> {
        let base = CompoundModes {
            optflow: false,
            refinemv: false,
            blend: CompoundType::default(),
            ..trial
        };
        let empty = || splot_core::tile::InlineVec::empty((0, base));
        let none = || Ok((0, empty()));
        if self.preset.compound_types == 0 {
            return none();
        }
        let Some(types) = codable(self.syntax.compound_types(leaf, base).map_err(Into::into))?
        else {
            return none();
        };
        if !types.masked && types.cwp.is_none() {
            return none();
        }
        let prediction = InterPrediction::Compound(base);
        let Some(mvs) = codable(self.syntax.inter_mvs(leaf, prediction).map_err(Into::into))?
        else {
            return none();
        };
        let refined = if self.coder.opfl_refine_type == REFINE_ALL {
            self.refined_prediction(leaf, trial)?
        } else {
            None
        };
        let rect = leaf_rect(leaf)?;
        let lists = [(base.refs.0, mvs[0]), (base.refs.1, mvs[1])];
        let CompoundScratch {
            source: s,
            p0,
            p1,
            de,
            ee,
            mask,
        } = &mut self.compound;
        motion.compound_inputs(self.syntax, (lists, base.filter), rect, [s, p0, p1])?;
        de.resize(s.len(), 0);
        ee.resize(s.len(), 0);
        let [dd, sde, see, floor] = kernels().compound_terms(s, (p0, p1), de, ee);
        let closed = blend_cost(dd, 32 * sde, 1024 * see);
        let average = match (refined.as_deref(), switchable_optflow) {
            (Some(blocks), _) => {
                let visible = self.coder.source.visible_luma()?;
                decoded_average_cost((s, p0, p1), rect, visible, blocks)?
            }
            (None, Some(blocks)) => {
                let visible = self.coder.source.visible_luma()?;
                closed.min(decoded_average_cost((s, p0, p1), rect, visible, blocks)?)
            }
            (None, None) => closed,
        };
        if see == 0 {
            return Ok((average, empty()));
        }
        #[cfg(test)]
        let has_refined = refined.is_some() || switchable_optflow.is_some();
        #[cfg(test)]
        TYPED_REFINED.set(TYPED_REFINED.get() + usize::from(has_refined));
        #[cfg(test)]
        if !has_refined
            && TYPED_UNITS.with_borrow(Option::is_some)
            && let Some(blocks) = luma_blocks(self.syntax, leaf, prediction)?
        {
            let visible = self.coder.source.visible_luma()?;
            let decoded = decoded_average_cost((s, p0, p1), rect, visible, &blocks)?;
            TYPED_UNITS.with_borrow_mut(|units| {
                if let Some(units) = units {
                    units.push((closed, decoded));
                }
            });
        }
        let mut out = empty();
        let mut add = |best: &mut Option<(i64, CompoundType)>| {
            best.take().map_or(Ok(()), |(cost, blend)| {
                out.push((cost, CompoundModes { blend, ..base })).ok_or(
                    crate::tile_writer::TileWriterError::Shape(
                        "more compound type families than variant slots",
                    ),
                )
            })
        };
        let keep = |cost: i64, blend: CompoundType, best: &mut Option<(i64, CompoundType)>| {
            #[cfg(test)]
            if cost < closed && cost >= average {
                TYPED_DROPPED.set(TYPED_DROPPED.get() + 1);
            }
            if cost < average && best.is_none_or(|(c, _)| cost < c) {
                *best = Some((cost, blend));
            }
        };
        let mut best = None;
        for (cwp, &weight) in (0u8..).zip(types.cwp.iter().flatten()).skip(1) {
            let m = 4 * i64::from(weight);
            keep(
                blend_cost(dd, m * sde, m * m * see),
                CompoundType::Average { cwp },
                &mut best,
            );
        }
        add(&mut best)?;
        let totals = (sde, see);
        let run_masks = (types.wedge || types.masked) && mask_can_beat(floor, average);
        if run_masks
            && types.wedge
            && let Some((cost, wedge)) = best_wedge((rect.2, rect.3), [dd, sde, see], (de, ee))
        {
            keep(cost, wedge, &mut best);
            add(&mut best)?;
        }
        if run_masks && types.masked {
            mask.resize(s.len(), 0);
            let shift = u32::from(self.coder.bit_depth.bits() - 8);
            kernels().diff_mask(p0, p1, shift, mask);
            let moments = kernels().mask_moments(mask, de, ee);
            let [mde, _, mmee] = moments;
            let plain = CompoundType::DiffWeighted { inverse: false };
            keep(blend_cost(dd, mde, mmee), plain, &mut best);
            let inverse = CompoundType::DiffWeighted { inverse: true };
            keep(inverse_cost(dd, totals, moments), inverse, &mut best);
            add(&mut best)?;
        }
        Ok((average, out))
    }
}

fn try_visible_decoded_average_cost(
    source: &[u16],
    (left, top, width, height): (usize, usize, usize, usize),
    blocks: &[(TransformBlock, Vec<u16>)],
) -> Option<i64> {
    if blocks.len() == 1 {
        let (tx, predicted) = &blocks[0];
        let (log2_w, log2_h) = tx_log2(tx.tx_size).ok()?;
        let (tx_w, tx_h) = (1usize << log2_w, 1usize << log2_h);
        if tx.x == left
            && tx.y == top
            && tx_w == width
            && tx_h == height
            && predicted.len() == source.len()
        {
            return Some(4096 * i64::try_from(kernels().sse_row(source, predicted)).ok()?);
        }
        return None;
    }
    if width > 64 || height > 64 || !width.is_multiple_of(4) || !height.is_multiple_of(4) {
        return None;
    }
    let cols4 = width / 4;
    let rows4 = height / 4;
    let mut seen = [0u64; 4];
    let mut sse = 0u64;
    for (tx, predicted) in blocks {
        let (log2_w, log2_h) = tx_log2(tx.tx_size).ok()?;
        let (tx_w, tx_h) = (1usize << log2_w, 1usize << log2_h);
        let off_x = tx.x.checked_sub(left)?;
        let off_y = tx.y.checked_sub(top)?;
        if off_x + tx_w > width
            || off_y + tx_h > height
            || !off_x.is_multiple_of(4)
            || !off_y.is_multiple_of(4)
            || tx_w < 4
            || tx_h < 4
            || predicted.len() != tx_w * tx_h
        {
            return None;
        }
        for ry in (off_y / 4)..((off_y + tx_h) / 4) {
            for rx in (off_x / 4)..((off_x + tx_w) / 4) {
                let bit = ry * cols4 + rx;
                let slot = &mut seen[bit / 64];
                let mask = 1u64 << (bit % 64);
                if (*slot & mask) != 0 {
                    return None;
                }
                *slot |= mask;
            }
        }
        let dims = crate::kernels::BlockDims::new(tx_w, tx_h).ok()?;
        sse = sse.checked_add(kernels().sse(
            &source[off_y * width + off_x..],
            width,
            predicted,
            tx_w,
            dims,
        ))?;
    }
    let total4 = cols4 * rows4;
    let covered: usize = seen.iter().map(|w| w.count_ones() as usize).sum();
    if covered != total4 {
        return None;
    }
    Some(4096 * i64::try_from(sse).ok()?)
}

/// The decoder's luma prediction of `prediction`, `None` when not codable.
fn luma_blocks(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    prediction: InterPrediction,
) -> Result<Option<LumaBlocks>> {
    let blocks = syntax.luma_prediction(leaf, prediction);
    let Some(blocks) = codable(blocks.map_err(Into::into))? else {
        return Ok(None);
    };
    let copied = blocks
        .into_iter()
        .map(|tx| Ok((tx, syntax.samples.copy(&tx)?)));
    copied.collect::<Result<_>>().map(Some)
}

/// [`blend_cost`] of the average whose visible samples are the decoder's
/// luma prediction `blocks`: `4096·(s - d)²` there, and the closed-form
/// `(64·s - 32·p0 - 32·p1)²` of the search predictions outside the visible
/// `(width, height)`, where the decoder predicts nothing to compare.
fn decoded_average_cost(
    (s, p0, p1): (&[u16], &[u16], &[u16]),
    (left, top, width, height): (usize, usize, usize, usize),
    visible: (usize, usize),
    blocks: &[(TransformBlock, Vec<u16>)],
) -> Result<i64> {
    if left + width <= visible.0
        && top + height <= visible.1
        && let Some(cost) = try_visible_decoded_average_cost(s, (left, top, width, height), blocks)
    {
        return Ok(cost);
    }
    let outside = || TileWriterError::Shape("prediction block outside the leaf");
    let mut decoded = vec![None; width * height];
    for (tx, samples) in blocks {
        let (log2_w, _) = tx_log2(tx.tx_size)?;
        let (Some(x), Some(y)) = (tx.x.checked_sub(left), tx.y.checked_sub(top)) else {
            return Err(outside());
        };
        for (row, predicted) in (y..).zip(samples.chunks_exact(1 << log2_w)) {
            let start = row * width + x;
            let cells = decoded
                .get_mut(start..start + predicted.len())
                .filter(|_| x + predicted.len() <= width)
                .ok_or_else(outside)?;
            for (cell, &d) in cells.iter_mut().zip(predicted) {
                *cell = Some(d);
            }
        }
    }
    let mut cost = 0i64;
    let samples = decoded.iter().zip(s).zip(p0.iter().zip(p1));
    for (i, ((&d, &s), (&p0, &p1))) in samples.enumerate() {
        let s = i64::from(s);
        let shown = left + i % width < visible.0 && top + i / width < visible.1;
        cost += match (shown, d) {
            (true, Some(d)) => 4096 * (s - i64::from(d)).pow(2),
            (true, None) => {
                return Err(TileWriterError::Shape(
                    "visible sample without a prediction",
                ));
            }
            (false, _) => (64 * s - 32 * i64::from(p0) - 32 * i64::from(p1)).pow(2),
        };
    }
    Ok(cost)
}

impl TrialCoder<'_, '_> {
    /// The decoder's luma prediction of `trial` when the decoder refines it
    /// with optical flow (`REFINE_ALL`), `None` otherwise.
    fn refined_prediction(
        &mut self,
        leaf: &LeafBlock,
        trial: CompoundModes,
    ) -> Result<Option<LumaBlocks>> {
        let refinements = self.syntax.compound_refinements(leaf, trial);
        if !codable(refinements.map_err(Into::into))?.is_some_and(|(.., refined)| refined) {
            return Ok(None);
        }
        luma_blocks(self.syntax, leaf, InterPrediction::Compound(trial))
    }

    /// For `trial` on a `REFINE_SWITCHABLE` leaf that reads `use_optflow`, the
    /// shortlist cost (luma SATD plus mode rate) and decoder luma prediction of
    /// `use_optflow = 1`; `None` otherwise or when not codable.
    pub(super) fn switchable_optflow(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
    ) -> Result<Option<(u64, LumaBlocks)>> {
        let refinements = self.syntax.compound_refinements(leaf, trial);
        if !codable(refinements.map_err(Into::into))?
            .is_some_and(|(reads_optflow, ..)| reads_optflow)
        {
            return Ok(None);
        }
        let prediction = InterPrediction::Compound(CompoundModes {
            optflow: true,
            ..trial
        });
        let Some(blocks) = luma_blocks(self.syntax, leaf, prediction)? else {
            return Ok(None);
        };
        let mut satd = 0;
        for (tx, _) in &blocks {
            satd += self.syntax.samples.block_satd(tx)?;
        }
        let mut sink = RateSink::adapting();
        self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
        Ok(Some((satd + motion.bits_cost(sink.bits), blocks)))
    }

    /// The list-1 vector of a same-reference `NEW_NEWMV` whose list 0 is
    /// `first`: the neighbour of `first` at one or one half sample whose
    /// two-vector average has the least luma SATD and strictly beats
    /// single-reference `first` by at least the exact mode and difference rate
    /// delta over single-reference `NEWMV`; `None` otherwise or without one
    /// inside the reference.
    pub(super) fn same_ref_partner(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        ref_frame: usize,
        first: MotionVector,
    ) -> Result<Option<MotionVector>> {
        let rect = leaf_rect(leaf)?;
        let mut best_single: Option<(u64, u64)> = None;
        let mut cached_satd: Option<(MotionVector, u64)> = None;
        for drl in 0..self.syntax.drl_count() {
            let single = InterPrediction::Single(InterModes {
                ref_frame,
                mode: InterMode::New,
                drl,
                mv: first,
                filter: InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            });
            let Some(snapped_single) = codable(snap_prediction(self.syntax, leaf, single))? else {
                continue;
            };
            let single_mv = match snapped_single {
                InterPrediction::Single(modes) => modes.mv,
                _ => first,
            };
            let satd = if let Some((mv, s)) = cached_satd
                && mv == single_mv
            {
                s
            } else {
                let Some(satd) = codable(motion.prediction_satd(
                    self.syntax,
                    &[(ref_frame, single_mv)],
                    InterpolationFilter::EightTap,
                    rect,
                ))?
                else {
                    continue;
                };
                cached_satd = Some((single_mv, satd));
                satd
            };
            let mut single_sink = RateSink::adapting();
            if codable(
                self.syntax
                    .price_inter_modes(leaf, snapped_single, &mut single_sink)
                    .map_err(Into::into),
            )?
            .is_none()
            {
                continue;
            }
            let cost = satd.saturating_add(motion.bits_cost(single_sink.bits));
            if best_single.is_none_or(|(best_cost, _)| cost < best_cost) {
                best_single = Some((cost, satd));
            }
        }
        let Some((single_cost, single_satd)) = best_single else {
            return Ok(None);
        };
        let mv_step = self.syntax.mv_step();
        let mut best: Option<(u64, MotionVector)> = None;
        for step in [FULL_PEL, FULL_PEL / 2] {
            if step < mv_step {
                continue;
            }
            for (dr, dc) in crate::motion_search::NEIGHBOURS {
                let partner = MotionVector {
                    row: first.row.saturating_add(dr * step),
                    col: first.col.saturating_add(dc * step),
                };
                let lists = [(ref_frame, first), (ref_frame, partner)];
                let Some(satd) = codable(motion.prediction_satd(
                    self.syntax,
                    &lists,
                    InterpolationFilter::EightTap,
                    rect,
                ))?
                else {
                    continue;
                };
                if satd < single_satd && best.is_none_or(|(cost, _)| satd < cost) {
                    best = Some((satd, partner));
                }
            }
        }
        let Some((best_satd, partner)) = best else {
            #[cfg(test)]
            SAME_REF_PARTNER_STATS.set({
                let [accepted, pre_rej, rate_rej] = SAME_REF_PARTNER_STATS.get();
                [accepted, pre_rej + 1, rate_rej]
            });
            return Ok(None);
        };
        let compound = InterPrediction::Compound(probe_compound_modes(
            (ref_frame, ref_frame),
            [first, partner],
        ));
        let Some(snapped_compound) = codable(snap_prediction(self.syntax, leaf, compound))? else {
            return Ok(None);
        };
        let Some(mvs) = codable(
            self.syntax
                .inter_mvs(leaf, snapped_compound)
                .map_err(Into::into),
        )?
        else {
            return Ok(None);
        };
        if mvs[0] == mvs[1] {
            #[cfg(test)]
            SAME_REF_PARTNER_STATS.set({
                let [accepted, pre_rej, rate_rej] = SAME_REF_PARTNER_STATS.get();
                [accepted, pre_rej + 1, rate_rej]
            });
            return Ok(None);
        }
        let pair_satd = if mvs == [first, partner] {
            best_satd
        } else {
            let Some(satd) = codable(motion.prediction_satd(
                self.syntax,
                &[(ref_frame, mvs[0]), (ref_frame, mvs[1])],
                InterpolationFilter::EightTap,
                rect,
            ))?
            else {
                return Ok(None);
            };
            satd
        };
        let mut compound_sink = RateSink::adapting();
        if codable(
            self.syntax
                .price_inter_modes(leaf, snapped_compound, &mut compound_sink)
                .map_err(Into::into),
        )?
        .is_none()
        {
            return Ok(None);
        }
        let compound_cost = pair_satd.saturating_add(motion.bits_cost(compound_sink.bits));
        let accepted = compound_cost < single_cost;
        #[cfg(test)]
        SAME_REF_PARTNER_STATS.set({
            let [acc, pre_rej, rate_rej] = SAME_REF_PARTNER_STATS.get();
            [
                acc + usize::from(accepted),
                pre_rej,
                rate_rej + usize::from(!accepted),
            ]
        });
        Ok(accepted.then_some(mvs[1]))
    }

    /// Evaluates one `JOINT_NEWMV` trial by snapping its coded list, deriving
    /// both motion vectors, pricing its mode and difference syntax, and adding
    /// its two-vector average SATD; returns `None` if uncodable or if the
    /// derived pair matches `skip_mvs`.
    fn eval_joint_new(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        rect: (usize, usize, usize, usize),
        trial: CompoundModes,
        skip_mvs: Option<[MotionVector; 2]>,
    ) -> Result<Option<(u64, [MotionVector; 2], CompoundModes)>> {
        let Some(InterPrediction::Compound(snapped)) = codable(snap_prediction(
            self.syntax,
            leaf,
            InterPrediction::Compound(trial),
        ))?
        else {
            return Ok(None);
        };
        let prediction = InterPrediction::Compound(snapped);
        let Some(mvs) = codable(self.syntax.inter_mvs(leaf, prediction).map_err(Into::into))?
        else {
            return Ok(None);
        };
        if skip_mvs == Some(mvs) {
            return Ok(None);
        }
        let Some(satd) = codable(motion.prediction_satd(
            self.syntax,
            &[(snapped.refs.0, mvs[0]), (snapped.refs.1, mvs[1])],
            InterpolationFilter::EightTap,
            rect,
        ))?
        else {
            return Ok(None);
        };
        let mut sink = RateSink::adapting();
        if codable(
            self.syntax
                .price_inter_modes(leaf, prediction, &mut sink)
                .map_err(Into::into),
        )?
        .is_none()
        {
            return Ok(None);
        }
        Ok(Some((
            satd.saturating_add(motion.bits_cost(sink.bits)),
            mvs,
            snapped,
        )))
    }

    /// Appends `JOINT_NEWMV` trials for `refs` across `0..self.preset.jmvd_scales`,
    /// refining the coded list's vector over `±1/2` and `±1/4` pel around the
    /// single-reference vector when a neighbour lowers joint SATD plus exact
    /// mode and difference rate.
    pub(super) fn push_refined_joint_new(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        refs: (usize, usize),
        mvs: [MotionVector; 2],
        trials: &mut Vec<CompoundModes>,
    ) -> Result<()> {
        let base_trial = CompoundModes {
            mode: CompoundMode::JointNew,
            ..probe_compound_modes(refs, mvs)
        };
        let Some(bases) = codable(
            self.syntax
                .compound_bases(leaf, &base_trial)
                .map_err(Into::into),
        )?
        else {
            return Ok(());
        };
        let coded_list = if bases[0].is_some() {
            0
        } else if bases[1].is_some() {
            1
        } else {
            return Ok(());
        };
        let rect = leaf_rect(leaf)?;
        let step = self.syntax.mv_step();
        let mut scale0: Option<(u64, [MotionVector; 2], CompoundModes)> = None;
        let mut best_nonzero: Option<(u64, [MotionVector; 2], CompoundModes)> = None;
        for jmvd_scale_mode in 0..self.preset.jmvd_scales {
            let initial = CompoundModes {
                jmvd_scale_mode,
                ..base_trial
            };
            let Some((mut best_cost, mut best_mvs, mut best_trial)) =
                self.eval_joint_new(leaf, motion, rect, initial, None)?
            else {
                continue;
            };
            for radius in [FULL_PEL / 2, FULL_PEL / 4] {
                if radius < step {
                    continue;
                }
                let center = best_mvs[coded_list];
                for (dr, dc) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let mut cand = best_trial;
                    cand.mvs[coded_list] = MotionVector {
                        row: center.row.saturating_add(dr * radius),
                        col: center.col.saturating_add(dc * radius),
                    };
                    let Some((cost, cand_mvs, cand_trial)) =
                        self.eval_joint_new(leaf, motion, rect, cand, Some(best_mvs))?
                    else {
                        continue;
                    };
                    if cost < best_cost {
                        (best_cost, best_mvs, best_trial) = (cost, cand_mvs, cand_trial);
                    }
                }
            }
            if jmvd_scale_mode == 0 {
                scale0 = Some((best_cost, best_mvs, best_trial));
            } else if scale0.is_none_or(|(_, mvs0, _)| best_mvs != mvs0)
                && best_nonzero.is_none_or(|(cost, ..)| best_cost < cost)
            {
                best_nonzero = Some((best_cost, best_mvs, best_trial));
            }
        }
        if let Some((cost0, _, trial0)) = scale0 {
            trials.push(trial0);
            if let Some((cost_nz, _, trial_nz)) = best_nonzero
                && cost_nz < cost0
            {
                trials.push(trial_nz);
            }
        } else if let Some((_, _, trial_nz)) = best_nonzero {
            trials.push(trial_nz);
        }
        Ok(())
    }

    /// Inserts `trial` with derived vectors `mvs` into `ranked` using exact
    /// mode and difference rate: on a matching `(mvs, refs)` entry, replaces
    /// the stored mode when `trial` costs strictly fewer bits; otherwise adds
    /// it ranked by luma SATD plus mode rate.
    pub(super) fn rank_compound_rate_aware(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
        mvs: [MotionVector; 2],
        ranked: &mut Vec<(u64, [MotionVector; 2], CompoundModes)>,
        ranked_rates: &mut Vec<(u64, Bits)>,
    ) -> Result<()> {
        let mut sink = RateSink::adapting();
        if codable(
            self.syntax
                .price_inter_modes(leaf, InterPrediction::Compound(trial), &mut sink)
                .map_err(Into::into),
        )?
        .is_none()
        {
            return Ok(());
        }
        let bits = sink.bits;
        let rate_cost = motion.bits_cost(bits);
        if let Some(pos) = ranked
            .iter()
            .position(|(_, seen, other)| *seen == mvs && other.refs == trial.refs)
        {
            if self.preset.compound_local_warp
                && ranked[pos].2.mode == CompoundMode::NewNew
                && trial.mode != CompoundMode::NewNew
            {
                return Ok(());
            }
            let (satd, replace) = if self.preset.implicit_mask
                || self.coder.opfl_refine_type == crate::gop::REFINE_ALL
            {
                let Some(satd) = self.compound_candidate_satd(leaf, motion, trial, mvs)? else {
                    return Ok(());
                };
                let new_cost = satd.saturating_add(rate_cost);
                (
                    satd,
                    new_cost < ranked[pos].0
                        || (new_cost == ranked[pos].0 && bits < ranked_rates[pos].1),
                )
            } else {
                (ranked_rates[pos].0, bits < ranked_rates[pos].1)
            };
            if replace {
                #[cfg(test)]
                COMPOUND_DEDUP_REPLACED.set({
                    let [total, joint] = COMPOUND_DEDUP_REPLACED.get();
                    let replaced_newnew = ranked[pos].2.mode == CompoundMode::NewNew
                        && trial.mode == CompoundMode::JointNew;
                    [total + 1, joint + usize::from(replaced_newnew)]
                });
                ranked_rates[pos] = (satd, bits);
                ranked[pos] = (satd.saturating_add(rate_cost), mvs, trial);
            }
            return Ok(());
        }
        let Some(satd) = self.compound_candidate_satd(leaf, motion, trial, mvs)? else {
            return Ok(());
        };
        ranked_rates.push((satd, bits));
        ranked.push((satd.saturating_add(rate_cost), mvs, trial));
        Ok(())
    }
}

/// Default `NEW_NEWMV` compound modes for probing optical-flow refinement.
fn probe_compound_modes(refs: (usize, usize), mvs: [MotionVector; 2]) -> CompoundModes {
    CompoundModes {
        refs,
        mode: CompoundMode::NewNew,
        drl: [0, 0],
        mvs,
        jmvd_scale_mode: 0,
        amvd: false,
        filter: InterpolationFilter::EightTap,
        optflow: false,
        refinemv: false,
        local_warp: false,
        blend: CompoundType::default(),
    }
}

/// First compound reference pair that reads `use_optflow` on `leaf`.
#[cold]
#[inline(never)]
fn first_opfl_pair(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
) -> Result<Option<(usize, usize)>> {
    for pair in syntax.compound_pairs() {
        let trial = probe_compound_modes(pair, [MotionVector::default(); 2]);
        if codable(syntax.compound_refinements(leaf, trial).map_err(Into::into))?
            .is_some_and(|(reads_optflow, ..)| reads_optflow)
        {
            return Ok(Some(pair));
        }
    }
    Ok(None)
}

/// Collects in-frame `probe4`-sized nodes of `node` on the deterministic sampling grid.
#[cold]
#[inline(never)]
fn collect_probe_nodes(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    (mi_rows, mi_cols, probe4, step4): (usize, usize, usize, usize),
    out: &mut Vec<PartitionNode>,
) -> Result<()> {
    let (row4, col4) = (node.row4(), node.col4());
    let (w, h) = node.dimensions()?;
    let (w4, h4) = (w / 4, h / 4);
    if row4 >= mi_rows || col4 >= mi_cols {
        return Ok(());
    }
    if w4 <= probe4 && h4 <= probe4 {
        let on_grid = if step4 > probe4 {
            row4 % step4 == 0 && col4 % step4 == 0
        } else {
            (row4 / probe4 + col4 / probe4) % 2 == 0
        };
        if row4 + probe4 <= mi_rows && col4 + probe4 <= mi_cols && on_grid {
            out.push(node);
        }
        return Ok(());
    }
    let partition = if w4 > 16 && w4 == h4 {
        Partition::Split
    } else if h4 >= w4 {
        Partition::Horz
    } else {
        Partition::Vert
    };
    for child in syntax.children(node, partition)? {
        let (cw, ch) = child.dimensions()?;
        let (cw4, ch4) = (cw / 4, ch / 4);
        if step4 > probe4
            && ((cw4 < step4 && child.col4() % step4 != 0)
                || (ch4 < step4 && child.row4() % step4 != 0))
        {
            continue;
        }
        collect_probe_nodes(syntax, child, (mi_rows, mi_cols, probe4, step4), out)?;
    }
    Ok(())
}

/// Luma SSE of the decoder prediction for compound `modes` at `leaf`, `None` if uncodable.
#[cold]
#[inline(never)]
fn prediction_sse(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    modes: CompoundModes,
) -> Result<Option<u64>> {
    let Some(blocks) = codable(
        syntax
            .luma_prediction(leaf, InterPrediction::Compound(modes))
            .map_err(Into::into),
    )?
    else {
        return Ok(None);
    };
    let mut sse = 0u64;
    for tx in &blocks {
        sse = sse.saturating_add(syntax.samples.block_sse(tx)?);
    }
    Ok(Some(sse))
}

/// Chooses `opfl_refine_type` (§ 5.18.3.2) for an eligible inter frame with a
/// frame-level probe heuristic: samples bidirectional `NEW_NEWMV` blocks that
/// read `use_optflow` with and without optical flow against `source`, and
/// compares `RdCost` across `REFINE_NONE`, `REFINE_SWITCHABLE` (estimating one
/// `use_optflow` bit per probed block), and `REFINE_ALL`.
#[cold]
#[inline(never)]
pub(crate) fn choose_opfl_refine_type(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    references: &EncoderReferences,
    source: &SourceFrame,
    (chroma, bit_depth, qindex): (PixelFormat, BitDepth, u32),
    (preset, context, cancel): (&PresetParams, PresetContext, &crate::cancel::CancelToken),
) -> crate::Result<u8> {
    if core.frame_type == Some(FrameType::Switch)
        || core.inter.is_none()
        || preset.compound_candidates == 0
    {
        return Ok(REFINE_NONE);
    }
    let initial = references
        .frame_start(core)
        .map_err(coding("initial CDFs"))?;
    let lambda = Lambda::from_qindex(qindex, bit_depth)
        .map_err(coding("lambda"))?
        .with_scale_pct(u16::from(preset.lambda_pct));
    let mut padded = None;
    let mut motion = None;
    let mut none_sse = 0u64;
    let mut all_sse = 0u64;
    let mut switch_sse = 0u64;
    let mut probed = 0u32;
    let mut chosen_pair = None;
    let mut nodes = Vec::new();
    let mut seeds0 = Vec::new();
    let mut seeds1 = Vec::new();
    for tile in 0..tile_count(core) {
        cancel.check()?;
        let mut writer = KeyFrameTileWriter::with_start(sequence, core, references, &initial, tile)
            .map_err(coding("tile setup"))?;
        let (mi_rows, mi_cols) = writer.syntax().mi_dimensions();
        let padded =
            padded.get_or_insert_with(|| PaddedSource::for_tile(source, chroma, writer.syntax()));
        writer.syntax_mut().samples.set_source(Arc::clone(padded));
        if motion.is_none() {
            motion = MotionSearch::new_cached(
                writer.syntax(),
                padded,
                (preset, context),
                lambda,
                Vec::new(),
                Some(references),
            )
            .map_err(coding("motion search"))?;
        }
        let Some(motion_search) = motion.as_ref() else {
            return Ok(REFINE_NONE);
        };
        let probe4 = if mi_rows >= 4 && mi_cols >= 4 { 4 } else { 2 };
        let step4 = if mi_rows.max(mi_cols) >= 64 {
            16
        } else {
            probe4
        };
        writer
            .probe_superblocks(|syntax, root| {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                nodes.clear();
                collect_probe_nodes(syntax, root, (mi_rows, mi_cols, probe4, step4), &mut nodes)?;
                for &node in &nodes {
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                    let leaf = syntax.leaf(node)?;
                    if !syntax.compound_allowed(&leaf) {
                        continue;
                    }
                    let pair = if let Some(pair) = chosen_pair {
                        pair
                    } else {
                        let Some(found) = first_opfl_pair(syntax, &leaf)? else {
                            continue;
                        };
                        chosen_pair = Some(found);
                        found
                    };
                    let rect = leaf_rect(&leaf)?;
                    let near = syntax.near_near_mvs(&leaf, pair)?;
                    seeds0.clear();
                    seeds1.clear();
                    for &(_, mvs) in &near {
                        seeds0.push(mvs[0]);
                        seeds1.push(mvs[1]);
                    }
                    let pred0 = seeds0.first().copied().unwrap_or_default();
                    let pred1 = seeds1.first().copied().unwrap_or_default();
                    let mv0 = motion_search.search(syntax, pair.0, rect, &seeds0, pred0)?;
                    let mv1 = motion_search.search(syntax, pair.1, rect, &seeds1, pred1)?;
                    let base = probe_compound_modes(pair, [mv0, mv1]);
                    let Some(InterPrediction::Compound(plain)) = codable(snap_prediction(
                        syntax,
                        &leaf,
                        InterPrediction::Compound(base),
                    ))?
                    else {
                        continue;
                    };
                    if !codable(
                        syntax
                            .compound_refinements(&leaf, plain)
                            .map_err(Into::into),
                    )?
                    .is_some_and(|(reads_optflow, ..)| reads_optflow)
                    {
                        continue;
                    }
                    let refined = CompoundModes {
                        optflow: true,
                        ..plain
                    };
                    if let (Some(plain_sse), Some(opfl_sse)) = (
                        prediction_sse(syntax, &leaf, plain)?,
                        prediction_sse(syntax, &leaf, refined)?,
                    ) {
                        none_sse = none_sse.saturating_add(plain_sse);
                        all_sse = all_sse.saturating_add(opfl_sse);
                        switch_sse = switch_sse.saturating_add(plain_sse.min(opfl_sse));
                        probed += 1;
                    }
                }
                Ok(())
            })
            .map_err(coding("OPFL refine choice"))?;
        cancel.check()?;
    }
    if probed == 0 {
        return Ok(REFINE_NONE);
    }
    let none_cost = RdCost {
        distortion: none_sse,
        rate: Bits::whole(2),
    }
    .cost(lambda);
    let all_cost = RdCost {
        distortion: all_sse,
        rate: Bits::whole(2),
    }
    .cost(lambda);
    let switch_cost = RdCost {
        distortion: switch_sse,
        rate: Bits::whole(1) + Bits::whole(probed),
    }
    .cost(lambda);
    if none_cost <= all_cost && none_cost <= switch_cost {
        Ok(REFINE_NONE)
    } else if all_cost <= switch_cost {
        Ok(REFINE_ALL)
    } else {
        Ok(REFINE_SWITCHABLE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Σ(64·s - (m·p0 + (64 - m)·p1))²`: 4096 times the squared error of
    /// the blend that gives `p0` the weight `m / 64`.
    fn explicit(s: &[u16], (p0, p1): (&[u16], &[u16]), weight: impl Fn(usize) -> i64) -> i64 {
        (0..s.len())
            .map(|i| {
                let m = weight(i);
                let r = 64 * i64::from(s[i]) - (m * i64::from(p0[i]) + (64 - m) * i64::from(p1[i]));
                r * r
            })
            .sum()
    }

    /// The closed-form cost of every wedge with both signs, both
    /// difference-weighted masks and every `cwp_idx` weight of both
    /// `Cwp_Weighting_Factor` rows equals the squared error of the blend the
    /// decoder's mask or weight gives (§ 7.13.3.14, § 7.13.3.27,
    /// § 7.13.3.28), on asymmetric 10-bit samples of a 16x8 block.
    #[test]
    fn closed_form_costs_equal_the_blend_error() {
        let (width, height) = (16, 8);
        let mut state = 0x9E37_79B9u32;
        let mut next = |range: u32| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state % range) as u16
        };
        let s: Vec<u16> = (0..width * height).map(|_| 200 + next(600)).collect();
        let p0: Vec<u16> = (0..width * height).map(|_| next(1024)).collect();
        let p1: Vec<u16> = (0..width * height).map(|_| 300 + next(500)).collect();
        let (mut de, mut ee) = (vec![0; s.len()], vec![0; s.len()]);
        let [dd, sde, see, _] = kernels().compound_terms(&s, (&p0, &p1), &mut de, &mut ee);
        let preds = (&p0[..], &p1[..]);
        let masks = wedge_masks((width, height)).unwrap();
        for (index, mask) in masks.samples.chunks_exact(s.len()).enumerate() {
            let inverse = splot_recon::wedge_mask_rows(width, height, index, true).unwrap();
            for (&m, &inverse) in mask.iter().zip(inverse.flatten()) {
                assert_eq!(64 - m, inverse);
            }
            let moments = kernels().mask_moments(mask, &de, &ee);
            let plain = explicit(&s, preds, |i| i64::from(mask[i]));
            assert_eq!(blend_cost(dd, moments[0], moments[2]), plain, "{index}");
            let signed = explicit(&s, preds, |i| 64 - i64::from(mask[i]));
            assert_eq!(inverse_cost(dd, (sde, see), moments), signed, "{index}");
        }
        let mut mask = vec![0u8; s.len()];
        kernels().diff_mask(&p0, &p1, 2, &mut mask);
        let moments = kernels().mask_moments(&mask, &de, &ee);
        let inverse = explicit(&s, preds, |i| 64 - i64::from(mask[i]));
        assert_eq!(inverse_cost(dd, (sde, see), moments), inverse);
        for weight in [8i64, 12, 4, 10, 6, 20, -4] {
            let blend = explicit(&s, preds, |_| 4 * weight);
            let m = 4 * weight;
            assert_eq!(blend_cost(dd, m * sde, m * m * see), blend, "{weight}");
        }
    }

    /// [`best_wedge`] of a block and the least cost of an exact search.
    fn both_searches(
        size: (usize, usize),
        s: &[u16],
        (p0, p1): (&[u16], &[u16]),
    ) -> ((i64, CompoundType), i64) {
        let (mut de, mut ee) = (vec![0; s.len()], vec![0; s.len()]);
        let [dd, sde, see, _] = kernels().compound_terms(s, (p0, p1), &mut de, &mut ee);
        let masks = wedge_masks(size).unwrap().samples.chunks_exact(s.len());
        let exact = masks
            .flat_map(|mask| {
                let moments = kernels().mask_moments(mask, &de, &ee);
                let plain = blend_cost(dd, moments[0], moments[2]);
                [plain, inverse_cost(dd, (sde, see), moments)]
            })
            .min();
        let found = best_wedge(size, [dd, sde, see], (&de, &ee));
        (found.unwrap(), exact.unwrap())
    }

    #[test]
    fn cell_ranking_is_exact_in_8x8_blocks() {
        let mut state = 0x2545_F491u32;
        let mut block = || -> Vec<u16> {
            let next = |_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % 1024) as u16
            };
            (0..64).map(next).collect()
        };
        for _ in 0..200 {
            let (s, p0, p1) = (block(), block(), block());
            let ((cost, _), exact) = both_searches((8, 8), &s, (&p0, &p1));
            assert_eq!(cost, exact);
        }
    }

    /// A 10-bit edge between two flat predictions is the blend of one wedge.
    #[test]
    fn cell_ranking_finds_the_wedge_of_an_edge() {
        for size in [(16, 16), (32, 16), (16, 64), (64, 64)] {
            let len = size.0 * size.1;
            let (p0, p1) = (vec![1023; len], vec![0; len]);
            for index in 0..WEDGE_TYPES as u8 {
                for sign in [false, true] {
                    let rows =
                        splot_recon::wedge_mask_rows(size.0, size.1, usize::from(index), sign);
                    let edge = rows.unwrap().flatten();
                    let s: Vec<u16> = edge.map(|&m| (u32::from(m) * 1023 / 64) as u16).collect();
                    let ((cost, wedge), exact) = both_searches(size, &s, (&p0, &p1));
                    assert_eq!(wedge, CompoundType::Wedge { index, sign }, "{size:?}");
                    assert_eq!(cost, exact);
                }
            }
        }
    }
}
