// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound type search (§ 5.20.7.16, § 5.20.7.6 `cwp_idx`): the two
//! single-reference predictions of a compound survivor are made once, and
//! every `cwp_idx` weight, wedge with both signs and difference-weighted mask
//! with both `mask_type` values is scored in closed form from their
//! per-sample terms ([`crate::kernels::compound`]). The best of each family
//! that beats `COMPOUND_AVERAGE` goes to the exact trial of the caller.

use std::sync::OnceLock;

use splot_core::headers::frame::{FrameHeaderCore, FrameType};
use splot_core::headers::sequence::SequenceHeader;
use splot_decode::encoder_syntax::{EncoderReferences, TransformBlock, tile_count};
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
}

/// `MAX_WEDGE_TYPES`: the `WedgeIndex` values of `Wedge_Angle_Dist_2_Index`
/// (§ 5.20.7.18).
const WEDGE_TYPES: usize = 68;
/// Luma block sides with wedge masks: 8, 16, 32 and 64.
const WEDGE_SIDES: usize = 4;

/// The § 7.13.3.27 wedge masks of each block size with `wedge_sign = 0`,
/// `WEDGE_TYPES` row-major masks per size, built on first use.
static WEDGE_MASKS: [OnceLock<Option<Box<[u8]>>>; WEDGE_SIDES * WEDGE_SIDES] =
    [const { OnceLock::new() }; WEDGE_SIDES * WEDGE_SIDES];

/// The wedge masks of a `width`x`height` luma block, `None` for a size
/// without them.
fn wedge_masks(width: usize, height: usize) -> Option<&'static [u8]> {
    let side = |n: usize| {
        (n.is_power_of_two() && (8..=64).contains(&n)).then(|| n.trailing_zeros() as usize - 3)
    };
    let slot = side(width)? * WEDGE_SIDES + side(height)?;
    WEDGE_MASKS[slot]
        .get_or_init(|| {
            let mut masks = Vec::with_capacity(WEDGE_TYPES * width * height);
            for index in 0..WEDGE_TYPES {
                let rows = splot_recon::wedge_mask_rows(width, height, index, false).ok()?;
                masks.extend(rows.flatten());
            }
            Some(masks.into_boxed_slice())
        })
        .as_deref()
}

/// `4096` times the squared error of the blend that gives `p0` the mask
/// `m / 64` and `p1` the rest, from `Σd²` and the mask moments
/// `[Σm·de, Σm²·ee]`.
const fn blend_cost(dd: i64, mde: i64, mmee: i64) -> i64 {
    4096 * dd - 128 * mde + mmee
}

/// [`blend_cost`] of the mask `64 - m`, from the totals `Σde`, `Σee` and
/// the moments `[Σm·de, Σm·ee, Σm²·ee]` of `m`.
const fn inverse_cost(dd: i64, (sde, see): (i64, i64), [mde, mee, mmee]: [i64; 3]) -> i64 {
    blend_cost(dd, 64 * sde - mde, 4096 * see - 128 * mee + mmee)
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
        de.clear();
        de.resize(s.len(), 0);
        ee.clear();
        ee.resize(s.len(), 0);
        let [dd, sde, see] = kernels().compound_terms(s, (p0, p1), de, ee);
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
        #[cfg(test)]
        let has_refined = refined.is_some() || switchable_optflow.is_some();
        #[cfg(test)]
        TYPED_REFINED.set(TYPED_REFINED.get() + usize::from(has_refined));
        #[cfg(test)]
        if !has_refined && TYPED_UNITS.with_borrow(Option::is_some) {
            let plain = self
                .syntax
                .luma_prediction(leaf, prediction)
                .map_err(Into::into);
            if let Some(blocks) = codable(plain)? {
                let visible = self.coder.source.visible_luma()?;
                let decoded = decoded_average_cost((s, p0, p1), rect, visible, &blocks)?;
                TYPED_UNITS.with_borrow_mut(|units| {
                    if let Some(units) = units {
                        units.push((closed, decoded));
                    }
                });
            }
        }
        let mut out = empty();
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
        if let Some((cost, blend)) = best.take() {
            out.push((cost, CompoundModes { blend, ..base }));
        }
        let totals = (sde, see);
        if let Some(masks) = types.wedge.then(|| wedge_masks(rect.2, rect.3)).flatten() {
            for (index, wedge) in (0u8..).zip(masks.chunks_exact(s.len())) {
                let moments = kernels().mask_moments(wedge, de, ee);
                let [mde, _, mmee] = moments;
                let plain = CompoundType::Wedge { index, sign: false };
                keep(blend_cost(dd, mde, mmee), plain, &mut best);
                let sign = CompoundType::Wedge { index, sign: true };
                keep(inverse_cost(dd, totals, moments), sign, &mut best);
            }
            if let Some((cost, blend)) = best.take() {
                out.push((cost, CompoundModes { blend, ..base }));
            }
        }
        if types.masked {
            mask.clear();
            mask.resize(s.len(), 0);
            let shift = u32::from(self.coder.bit_depth.bits() - 8);
            kernels().diff_mask(p0, p1, shift, mask);
            let moments = kernels().mask_moments(mask, de, ee);
            let [mde, _, mmee] = moments;
            let plain = CompoundType::DiffWeighted { inverse: false };
            keep(blend_cost(dd, mde, mmee), plain, &mut best);
            let inverse = CompoundType::DiffWeighted { inverse: true };
            keep(inverse_cost(dd, totals, moments), inverse, &mut best);
            if let Some((cost, blend)) = best.take() {
                out.push((cost, CompoundModes { blend, ..base }));
            }
        }
        Ok((average, out))
    }
}

/// [`blend_cost`] of the average whose visible samples are the decoder's
/// luma prediction `blocks`: `4096·(s - d)²` there, and the closed-form
/// `(64·s - 32·p0 - 32·p1)²` of the search predictions outside the visible
/// `(width, height)`, where the decoder predicts nothing to compare.
#[cold]
#[inline(never)]
fn decoded_average_cost(
    (s, p0, p1): (&[u16], &[u16], &[u16]),
    (left, top, width, height): (usize, usize, usize, usize),
    visible: (usize, usize),
    blocks: &[(TransformBlock, Vec<u16>)],
) -> Result<i64> {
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
    #[cold]
    #[inline(never)]
    fn refined_prediction(
        &mut self,
        leaf: &LeafBlock,
        trial: CompoundModes,
    ) -> Result<Option<LumaBlocks>> {
        let refinements = self.syntax.compound_refinements(leaf, trial);
        if !codable(refinements.map_err(Into::into))?.is_some_and(|(.., refined)| refined) {
            return Ok(None);
        }
        let prediction = InterPrediction::Compound(trial);
        codable(
            self.syntax
                .luma_prediction(leaf, prediction)
                .map_err(Into::into),
        )
    }

    /// For `trial` on a `REFINE_SWITCHABLE` leaf that reads `use_optflow`, the
    /// shortlist cost (luma SATD plus mode rate) and decoder luma prediction of
    /// `use_optflow = 1`; `None` otherwise or when not codable.
    #[cold]
    #[inline(never)]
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
        let Some(blocks) = codable(
            self.syntax
                .luma_prediction(leaf, prediction)
                .map_err(Into::into),
        )?
        else {
            return Ok(None);
        };
        let mut satd = 0;
        for (tx, samples) in &blocks {
            satd += self.coder.source.satd(tx, samples)?;
        }
        let mut sink = RateSink::adapting();
        self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
        Ok(Some((satd + motion.bits_cost(sink.bits), blocks)))
    }

    /// The list-1 vector of a same-reference `NEW_NEWMV` whose list 0 is
    /// `first`: the neighbour of `first` at one or one half sample whose
    /// two-vector average has the least luma SATD; `None` without one inside
    /// the reference.
    pub(super) fn same_ref_partner(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        ref_frame: usize,
        first: MotionVector,
    ) -> Result<Option<MotionVector>> {
        let rect = leaf_rect(leaf)?;
        let mut best: Option<(u64, MotionVector)> = None;
        for step in [FULL_PEL, FULL_PEL / 2] {
            for (dr, dc) in crate::motion_search::NEIGHBOURS {
                let partner = MotionVector {
                    row: first.row + dr * step,
                    col: first.col + dc * step,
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
                if best.is_none_or(|(cost, _)| satd < cost) {
                    best = Some((satd, partner));
                }
            }
        }
        Ok(best.map(|(_, partner)| partner))
    }
}

/// Default `NEW_NEWMV` compound modes for probing optical-flow refinement.
#[cold]
#[inline(never)]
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
    padded: &PaddedSource,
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
    for (tx, samples) in &blocks {
        sse = sse.saturating_add(padded.sse(tx, samples)?);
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
    let lambda = Lambda::from_qindex(qindex, bit_depth).map_err(coding("lambda"))?;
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
        let sb4 = writer.syntax().superblock_size4();
        let padded = padded.get_or_insert_with(|| {
            PaddedSource::new(source, chroma, mi_cols * 4 + sb4 * 4, mi_rows * 4 + sb4 * 4)
        });
        if motion.is_none() {
            motion = MotionSearch::new(
                writer.syntax(),
                padded,
                (preset, context),
                lambda,
                Vec::new(),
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
                        prediction_sse(syntax, padded, &leaf, plain)?,
                        prediction_sse(syntax, padded, &leaf, refined)?,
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
        let [dd, sde, see] = kernels().compound_terms(&s, (&p0, &p1), &mut de, &mut ee);
        let preds = (&p0[..], &p1[..]);
        let masks = wedge_masks(width, height).unwrap();
        for (index, mask) in masks.chunks_exact(s.len()).enumerate() {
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
}
