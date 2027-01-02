// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CCSO search (§ 7.19).
//!
//! One statistics pass per candidate classification reads the deblocked luma,
//! the CDEF output and the source, and keeps `source - filtered` and a count
//! per class of every unit; each CCSO unit row is one worker-pool job. Every
//! band and edge variant of a candidate is a sum of these classes, so no
//! candidate runs the filter. A variant takes the offset of each class that minimizes the squared
//! error plus the `ccso_offset_idx` rate, turns each unit on or off with the
//! exact `ccso_blk` rate of the adapting CDF, and refits the offsets on the
//! units that stay on.

use crate::encoder_syntax::{
    CcsoBlockMap, CcsoGrid, EncoderReferences, FrameStart, ccso_offset, tile_count,
};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::{CcsoOffsets, CcsoPlaneParams, FrameType, ccso_quant_step};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::symbol::Symbol;
use splot_parallel::WorkerPool;

use super::coding;
use super::samples::{FilterFrames, UnitRow};
use super::weights::{scale_i64_q8, scale_u64_q8};
use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;

use crate::kernels::ccso::{BO_BANDS, EDGE_CLASSES};
use crate::rd::{Bits, Lambda, qindex_8bit, symbol_cost, unary_cost};

/// Default `(ccso_ext_filter, ccso_scale_idx, ccso_quant_idx)` ladder for
/// 8-bit frames at low/mid qindex; slot `0` is always `(0, 0, 0)`.
const LADDER_8BIT: [(u8, u8, u8); 8] = [
    (0, 0, 0),
    (1, 0, 0),
    (0, 0, 1),
    (1, 0, 1),
    (2, 0, 0),
    (3, 0, 0),
    (0, 1, 1),
    (1, 1, 1),
];
/// 8-bit high-qindex (`qindex_8bit >= 160`) ladder prioritizing `scale = 1`.
const LADDER_8BIT_HI: [(u8, u8, u8); 8] = [
    (0, 0, 0),
    (0, 1, 0),
    (1, 1, 0),
    (1, 0, 0),
    (0, 0, 1),
    (1, 0, 1),
    (2, 0, 0),
    (3, 0, 0),
];
/// 10-bit ladder targeting the `quantStep = 40..96` (`scale = 1..=2`) range.
const LADDER_10BIT: [(u8, u8, u8); 8] = [
    (0, 0, 0),
    (0, 1, 0),
    (1, 1, 0),
    (0, 1, 1),
    (1, 1, 1),
    (2, 1, 0),
    (3, 1, 0),
    (0, 2, 0),
];
/// `ccso_offset_idx` values.
const OFFSET_INDICES: u8 = 8;
/// The `ccso_blk` CDF contexts.
const BLK_CONTEXTS: usize = 4;

/// What the search reads.
pub(super) struct CcsoInput<'a> {
    pub(super) seq: &'a SequenceHeader,
    /// A header of the frame whose every plane codes CCSO.
    pub(super) core: &'a splot_core::headers::frame::FrameHeaderCore,
    pub(super) start: &'a FrameStart,
    pub(super) frames: &'a FilterFrames<'a>,
    pub(super) lambdas: [Lambda; 3],
    pub(super) pool: Option<&'a WorkerPool>,
    /// The references whose saved parameters a plane may reuse, with
    /// `ccso_reuse` above `0`.
    pub(super) reuse: Option<&'a EncoderReferences>,
    /// With `reuse`, a plane may also take `sb_reuse_ccso`: the saved
    /// `ccso_blk` flags of a reference (`ccso_reuse` 2).
    pub(super) reuse_blocks: bool,
    /// When true (`fast_filter_search >= 2`), evaluate only the first ladder
    /// candidate (`edge_clf = false`) plus band-only (`band_log2 <= 3`) and
    /// primary/closest-reference `reuse_ccso`.
    pub(super) fast: bool,
    /// Leaves CCSO off in the chroma planes.
    pub(super) luma_only: bool,
    #[cfg(test)]
    pub(super) trial_counts: Option<&'a std::sync::Arc<super::TrialCounts>>,
}

/// The CCSO parameters of each plane, `ccso_blk` per plane and unit, and luma RD cost.
pub(super) type CcsoChoice = ([CcsoPlaneParams; 3], Vec<Vec<u8>>, i128);

/// The plane parameters of `ccso_planes = 1` that every unit map accepts.
pub(super) fn placeholder_plane() -> CcsoPlaneParams {
    CcsoPlaneParams {
        ccso_planes: true,
        ccso_bo_only: Some(true),
        ccso_scale_idx: Some(0),
        ccso_quant_idx: Some(0),
        ccso_ext_filter: Some(0),
        ccso_edge_clf: Some(false),
        ccso_max_band_log2: Some(0),
        ccso_offset_idx: CcsoOffsets::from_iter_checked([0]).unwrap_or_default(),
        ..CcsoPlaneParams::default()
    }
}

/// One way to merge the statistics classes into coded classes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Variant {
    candidate: usize,
    ext: u8,
    scale: u8,
    quant: u8,
    bo_only: bool,
    edge_clf: bool,
    band_log2: u8,
}

impl Variant {
    const fn edge_interval(self) -> usize {
        match (self.bo_only, self.edge_clf) {
            (true, _) => 1,
            (false, true) => 2,
            (false, false) => EDGE_CLASSES,
        }
    }

    const fn classes(self) -> usize {
        (self.edge_interval() * self.edge_interval()) << self.band_log2
    }
}

/// A plane decision and its cost relative to CCSO off.
#[derive(Clone)]
struct PlaneChoice {
    params: CcsoPlaneParams,
    on: Vec<bool>,
    cost: i128,
}

enum EvalOutcome {
    Evaluated(PlaneChoice),
    Pruned(i128),
}

type BlkCdfs = [[u16; 3]; BLK_CONTEXTS];
const EMPTY_BLK_CDFS: BlkCdfs = [[0; 3]; BLK_CONTEXTS];

#[derive(Default)]
struct CcsoScratch {
    tiles: Vec<(CcsoBlockMap, Vec<(usize, usize)>)>,
    totals: Vec<(i64, u64)>,
    offsets: Vec<(u8, i32)>,
    deltas: Vec<i64>,
    on: Vec<bool>,
    next_flags: Vec<bool>,
}

impl CcsoScratch {
    fn new(input: &CcsoInput<'_>) -> Result<Self> {
        let count = tile_count(input.core);
        let mut tiles = Vec::with_capacity(count);
        for tile in 0..count {
            let map = CcsoBlockMap::new(input.seq, input.core, tile).map_err(coding("ccso map"))?;
            let units = map.units();
            tiles.push((map, units));
        }
        Ok(Self {
            tiles,
            ..Self::default()
        })
    }
}

struct PlaneSearch {
    cdfs: BlkCdfs,
    best: Option<PlaneChoice>,
    reuse_choices: Vec<PlaneChoice>,
    stage1_scores: Vec<(usize, i128)>,
    top_fresh: Vec<(Variant, i128)>,
    best_bo: [Option<(Variant, i128)>; 4],
}

impl PlaneSearch {
    fn new(cdfs: BlkCdfs) -> Self {
        Self {
            cdfs,
            best: None,
            reuse_choices: Vec::new(),
            stage1_scores: Vec::new(),
            top_fresh: Vec::new(),
            best_bo: [None, None, None, None],
        }
    }

    fn cutoff(&self) -> Option<i128> {
        (!forced() && !forced_reuse()).then(|| self.best.as_ref().map_or(0, |b| b.cost.min(0)))
    }

    fn record_fresh(&mut self, variant: Variant, outcome: EvalOutcome, stage1_idx: Option<usize>) {
        let score = match outcome {
            EvalOutcome::Evaluated(choice) => {
                let cost = choice.cost;
                if self.best.as_ref().is_none_or(|b| cost < b.cost) {
                    self.best = Some(choice);
                }
                if !variant.bo_only {
                    if let Some(slot) = self.top_fresh.iter_mut().find(|(v, _)| *v == variant) {
                        slot.1 = slot.1.min(cost);
                    } else if self.top_fresh.len() < 4 {
                        self.top_fresh.push((variant, cost));
                    } else if let Some((pos, &(_, worst))) =
                        self.top_fresh.iter().enumerate().max_by_key(|(_, e)| e.1)
                        && cost < worst
                    {
                        self.top_fresh[pos] = (variant, cost);
                    }
                }
                cost
            }
            EvalOutcome::Pruned(lb) => lb,
        };
        if let Some(idx) = stage1_idx
            && let Some(entry) = self.stage1_scores.iter_mut().find(|(c, _)| *c == idx)
        {
            entry.1 = entry.1.min(score);
        } else if let Some(idx) = stage1_idx {
            self.stage1_scores.push((idx, score));
        }
    }

    fn record_bo(&mut self, variant: Variant, outcome: EvalOutcome) {
        if let EvalOutcome::Evaluated(choice) = outcome {
            let cost = choice.cost;
            if self.best.as_ref().is_none_or(|b| cost < b.cost) {
                self.best = Some(choice);
            }
            let slot = &mut self.best_bo[usize::from(variant.scale)];
            if slot.as_ref().is_none_or(|&(_, c)| cost < c) {
                *slot = Some((variant, cost));
            }
        }
    }
}

/// `delta` squared error plus `bits` at `lambda`, scaled as [`crate::rd::RdCost`].
pub(super) fn rd(delta: i64, bits: Bits, lambda: Lambda) -> i128 {
    (i128::from(delta) << (16 + Bits::FRAC_BITS))
        + i128::from(lambda.sse_per_bit_q16()) * i128::from(bits.0)
}

/// The squared-error change of adding `offset` to `count` samples whose
/// errors sum to `sum`.
const fn offset_delta(sum: i64, count: u64, offset: i32) -> i64 {
    let offset = offset as i64;
    count as i64 * offset * offset - 2 * offset * sum
}

fn bit_depth_and_q8(input: &CcsoInput<'_>) -> (u32, u32) {
    let depth = input.frames.info().bit_depth();
    let base_q = input.core.quantization_params.map_or(128, |q| q.base_q_idx);
    (u32::from(depth.bits()), qindex_8bit(base_q, depth))
}

fn stage1_candidates(full_ladder: &[(u8, u8, u8)], reused: &Reused) -> (Vec<(u8, u8, u8)>, usize) {
    let mut triples: Vec<(u8, u8, u8)> = Vec::with_capacity(24);
    let mut push = |entry: (u8, u8, u8)| {
        if full_ladder.contains(&entry) && !triples.contains(&entry) {
            triples.push(entry);
        }
    };
    for &entry in full_ladder.iter().take(8) {
        push(entry);
    }
    let base_scale = full_ladder.get(1).map_or(0, |&(_, s, _)| s);
    for ext in 4..7u8 {
        push((ext, base_scale, 0));
        push((ext, base_scale, 1));
    }
    for entry in [
        (0, (base_scale + 1).min(3), 0),
        (0, (base_scale + 2).min(3), 2),
        (0, 0, 2),
        (0, 1, 2),
        (0, 2, 1),
        (1, (base_scale + 1).min(3), 2),
        (2, (base_scale + 1).min(3), 1),
    ] {
        push(entry);
    }
    let fresh_len = triples.len();
    for &(ext, scale, quant) in &reused.triples {
        let entry = (ext, scale, quant);
        if !triples.contains(&entry) {
            triples.push(entry);
        }
    }
    (triples, fresh_len)
}

#[inline(never)]
fn evaluate_bo_only(
    input: &CcsoInput<'_>,
    rows: &[UnitRow],
    (plane, grid_cols): (usize, usize),
    (bo_scales, bo_band_log2): (&[u8], u8),
    unit_weights: Option<&[u32]>,
    state: &mut PlaneSearch,
    scratch: &mut CcsoScratch,
) -> Result<()> {
    if bo_scales.is_empty() || rows.is_empty() || rows[0].1.is_empty() {
        return Ok(());
    }
    let mut band_buf = Vec::new();
    fold_bands_base(rows, (plane, grid_cols), &mut band_buf);
    for _ in bo_band_log2..6 {
        halve_bands(&mut band_buf);
    }
    for band_log2 in (0..=bo_band_log2).rev() {
        if !(forced() && band_log2 <= 3) {
            for &scale in bo_scales {
                let variant = Variant {
                    candidate: 0,
                    ext: 0,
                    scale,
                    quant: 0,
                    bo_only: true,
                    edge_clf: false,
                    band_log2,
                };
                let cutoff = state.cutoff();
                let outcome = evaluate_fresh(
                    input,
                    (plane, &state.cdfs, grid_cols),
                    &band_buf,
                    variant,
                    unit_weights,
                    cutoff,
                    scratch,
                )?;
                state.record_bo(variant, outcome);
            }
        }
        if band_log2 > 0 {
            halve_bands(&mut band_buf);
        }
    }
    Ok(())
}

#[inline(never)]
fn evaluate_fresh_batch(
    input: &CcsoInput<'_>,
    rows: &[UnitRow],
    (plane, grid_cols): (usize, usize),
    (triples, fresh_len, record_stage1): (&[(u8, u8, u8)], usize, bool),
    unit_weights: Option<&[u32]>,
    state: &mut PlaneSearch,
    scratch: &mut CcsoScratch,
) -> Result<()> {
    if forced() {
        return Ok(());
    }
    let mut edge9_buf = Vec::new();
    let mut edge4_buf = Vec::new();
    let layout = (plane, grid_cols, triples.len());
    for candidate in 0..fresh_len {
        let (ext, scale, quant) = triples[candidate];
        let quant_step = ccso_quant_step(scale, quant);
        let edge = !input.fast && quant_step != 0;
        fold_edge_base(rows, layout, candidate, &mut edge9_buf);
        if candidate > 0
            && let Some(limit) = state.cutoff()
        {
            let min_classes = if edge { 4 } else { EDGE_CLASSES * EDGE_CLASSES };
            let min_hdr = base_header_bits(
                input,
                Variant {
                    candidate,
                    ext,
                    scale,
                    quant,
                    bo_only: false,
                    edge_clf: edge,
                    band_log2: 0,
                },
            ) + Bits::whole(min_classes as u32);
            let cand_lb = rd(
                min_unit_dist(
                    &edge9_buf,
                    EDGE_CLASSES * EDGE_CLASSES * 8,
                    scale,
                    unit_weights,
                ),
                min_hdr,
                input.lambdas[plane],
            );
            if cand_lb >= limit {
                if record_stage1 {
                    state.stage1_scores.push((candidate, cand_lb));
                }
                continue;
            }
        }
        for band_log2 in (0..4u8).rev() {
            if band_log2 < 3 {
                halve_bands(&mut edge9_buf);
            }
            let v_no_edge = Variant {
                candidate,
                ext,
                scale,
                quant,
                bo_only: false,
                edge_clf: false,
                band_log2,
            };
            let cutoff = state.cutoff();
            let outcome = evaluate_fresh(
                input,
                (plane, &state.cdfs, grid_cols),
                &edge9_buf,
                v_no_edge,
                unit_weights,
                cutoff,
                scratch,
            )?;
            state.record_fresh(v_no_edge, outcome, record_stage1.then_some(candidate));
            if edge {
                let v_edge = Variant {
                    edge_clf: true,
                    ..v_no_edge
                };
                collapse_edges_to_4(&edge9_buf, band_log2, &mut edge4_buf);
                let cutoff = state.cutoff();
                let outcome = evaluate_fresh(
                    input,
                    (plane, &state.cdfs, grid_cols),
                    &edge4_buf,
                    v_edge,
                    unit_weights,
                    cutoff,
                    scratch,
                )?;
                state.record_fresh(v_edge, outcome, record_stage1.then_some(candidate));
            }
        }
    }
    Ok(())
}

fn stage2_new_top(prev: &[(Variant, i128)], current: &[(Variant, i128)]) -> Vec<Variant> {
    current
        .iter()
        .filter(|&&(v, _)| !prev.iter().any(|&(pv, _)| pv == v))
        .map(|&(v, _)| v)
        .collect()
}

#[inline(never)]
fn evaluate_sb_reuse_shortlist(
    input: &CcsoInput<'_>,
    rows: &[UnitRow],
    (plane, grid_cols, triples_len): (usize, usize, usize),
    (reused, shortlist): (&Reused, &[Variant]),
    unit_weights: Option<&[u32]>,
    out: &mut Vec<PlaneChoice>,
    scratch: &mut CcsoScratch,
) -> Result<()> {
    let mut blocks_iter = reused.blocks(plane).peekable();
    if blocks_iter.peek().is_none() {
        return Ok(());
    }
    let blocks: Vec<(u32, &[bool])> = blocks_iter.collect();
    let mut merged_buf = Vec::new();
    let ref_bits = Bits::whole(ref_index_bits(input));
    let mut seen: Vec<Variant> = Vec::with_capacity(shortlist.len());
    for &variant in shortlist {
        if forced() && variant.band_log2 <= 3 {
            continue;
        }
        if seen.contains(&variant) {
            continue;
        }
        seen.push(variant);
        fold_variant(
            rows,
            (plane, grid_cols, triples_len),
            variant,
            &mut merged_buf,
        );
        for &(ref_index, on) in &blocks {
            let mut choice = evaluate_fixed(
                input,
                (plane, &EMPTY_BLK_CDFS, grid_cols),
                &merged_buf,
                variant,
                unit_weights,
                (None, Some(on)),
                scratch,
            )?;
            choice.cost += rd(0, ref_bits, input.lambdas[plane]);
            choice.params.sb_reuse_ccso = true;
            choice.params.ccso_ref_idx = Some(ref_index);
            out.push(choice);
        }
    }
    Ok(())
}

/// The CCSO choice of each plane, `candidates` ladder entries deep.
/// `bo_band_log2`, `3..=6`, is the largest `ccso_max_band_log2` of the band
/// offsets; when `bo_all_scales` is true, band-only mode evaluates all four
/// `ccso_scale_idx` values (`0..=3`, § 5.18.7.12).
pub(super) fn search(
    input: &CcsoInput<'_>,
    candidates: usize,
    (bo_band_log2, bo_all_scales): (u8, bool),
) -> Result<CcsoChoice> {
    let candidates = if input.fast {
        candidates.min(1)
    } else {
        candidates
    };
    let bo_band_log2 = if input.fast {
        bo_band_log2.min(3)
    } else {
        bo_band_log2
    };
    let grid = CcsoGrid::new(input.seq, input.core).map_err(coding("ccso grid"))?;
    let (bit_depth, q8) = bit_depth_and_q8(input);
    let full_ladder = ladder(candidates, bit_depth, q8);
    let planes = if input.luma_only || input.seq.general.chroma_format_idc.is_monochrome() {
        1
    } else {
        3
    };
    let reused = reuse_sources(input, planes)?;
    let two_stage = candidates > 16 && !input.fast;
    let bo_scales = active_bo_scales(&full_ladder, bo_all_scales);
    let collect_bands = !bo_scales.is_empty() || reused.collect_bands;

    let (triples1, fresh_len1) = if two_stage {
        stage1_candidates(&full_ladder, &reused)
    } else {
        let mut t = full_ladder.clone();
        for &rt in &reused.triples {
            if !t.contains(&rt) {
                t.push(rt);
            }
        }
        (t, full_ladder.len())
    };
    let reused_idx1: Vec<usize> = reused
        .sources
        .iter()
        .map(|s| {
            if s.saved.ccso_bo_only == Some(true) {
                0
            } else {
                let triple = (
                    s.saved.ccso_ext_filter.unwrap_or(0),
                    s.saved.ccso_scale_idx.unwrap_or(0),
                    s.saved.ccso_quant_idx.unwrap_or(0),
                );
                triples1.iter().position(|&t| t == triple).unwrap_or(0)
            }
        })
        .collect();

    let mut states: Vec<PlaneSearch> = input
        .start
        .ccso_blk_cdfs(planes)
        .map_err(coding("ccso_blk CDF"))?
        .into_iter()
        .map(PlaneSearch::new)
        .collect();
    let mut scratch = CcsoScratch::new(input)?;

    let rows1 = map_tiles(input.pool, (0..grid.rows).collect(), |row| {
        let (frames, core) = (input.frames, input.core);
        frames.ccso_stats(core, (grid, row), (planes, collect_bands), &triples1)
    })?;
    let unit_weights = input.frames.has_weights().then(|| {
        let side = 1usize << grid.luma_size_log2;
        (0..grid.rows * grid.cols)
            .map(|u| {
                let (r, c) = (u / grid.cols, u % grid.cols);
                input
                    .frames
                    .rect_weight_q8((c * side, r * side, side, side))
            })
            .collect::<Vec<u32>>()
    });
    let weights_ref = unit_weights.as_deref();

    for (plane, state) in states.iter_mut().enumerate() {
        evaluate_bo_only(
            input,
            &rows1,
            (plane, grid.cols),
            (&bo_scales, bo_band_log2),
            weights_ref,
            state,
            &mut scratch,
        )?;
        evaluate_fresh_batch(
            input,
            &rows1,
            (plane, grid.cols),
            (&triples1, fresh_len1, two_stage),
            weights_ref,
            state,
            &mut scratch,
        )?;
        state.reuse_choices = reuse_choices(
            input,
            (plane, &state.cdfs, grid),
            (&reused, &reused_idx1),
            (&triples1, &rows1),
            weights_ref,
            &mut scratch,
        )?;
        let mut shortlist: Vec<Variant> = state.top_fresh.iter().map(|&(v, _)| v).collect();
        for &(v, _) in state.best_bo.iter().flatten() {
            shortlist.push(v);
        }
        evaluate_sb_reuse_shortlist(
            input,
            &rows1,
            (plane, grid.cols, triples1.len()),
            (&reused, &shortlist),
            weights_ref,
            &mut state.reuse_choices,
            &mut scratch,
        )?;
    }

    let stage2_triples = if two_stage {
        let k = if candidates >= 112 { 6 } else { 4 };
        let mut stage2 = Vec::new();
        for state in &mut states {
            crate::sort_small_by_key(&mut state.stage1_scores, |&(idx, cost)| (cost, idx));
            for &(cand, _) in state.stage1_scores.iter().take(k) {
                let (ext, scale, quant) = triples1[cand];
                for ds in -1i8..=1 {
                    let s = scale as i8 + ds;
                    if !(0..4).contains(&s) {
                        continue;
                    }
                    for dq in -1i8..=1 {
                        let q = quant as i8 + dq;
                        if !(0..4).contains(&q) {
                            continue;
                        }
                        let neighbor = (ext, s as u8, q as u8);
                        if full_ladder.contains(&neighbor)
                            && !triples1.contains(&neighbor)
                            && !stage2.contains(&neighbor)
                        {
                            stage2.push(neighbor);
                        }
                    }
                }
            }
        }
        stage2
    } else {
        Vec::new()
    };

    drop(rows1);

    if !stage2_triples.is_empty() {
        let rows2 = map_tiles(input.pool, (0..grid.rows).collect(), |row| {
            let (frames, core) = (input.frames, input.core);
            frames.ccso_stats(core, (grid, row), (planes, false), &stage2_triples)
        })?;
        for (plane, state) in states.iter_mut().enumerate() {
            let prev_top = state.top_fresh.clone();
            evaluate_fresh_batch(
                input,
                &rows2,
                (plane, grid.cols),
                (&stage2_triples, stage2_triples.len(), false),
                weights_ref,
                state,
                &mut scratch,
            )?;
            let new_top = stage2_new_top(&prev_top, &state.top_fresh);
            if !new_top.is_empty() {
                evaluate_sb_reuse_shortlist(
                    input,
                    &rows2,
                    (plane, grid.cols, stage2_triples.len()),
                    (&reused, &new_top),
                    weights_ref,
                    &mut state.reuse_choices,
                    &mut scratch,
                )?;
            }
        }
    }

    let mut params: [CcsoPlaneParams; 3] = Default::default();
    let mut blocks = Vec::new();
    let mut luma_cost = 0i128;
    for (plane, mut state) in states.into_iter().enumerate() {
        let force = forced_reuse() && !state.reuse_choices.is_empty();
        if force {
            state.best = None;
        }
        for choice in state.reuse_choices {
            if state.best.as_ref().is_none_or(|b| choice.cost < b.cost) {
                state.best = Some(choice);
            }
        }
        if let Some(choice) = state.best.filter(|c| c.cost < 0 || forced() || force) {
            if plane == 0 {
                luma_cost = choice.cost;
            }
            params[plane] = choice.params;
            blocks.resize(plane + 1, Vec::new());
            blocks[plane] = choice.on.iter().map(|&on| u8::from(on)).collect();
        }
    }
    Ok((params, blocks, luma_cost))
}

fn active_bo_scales(ladder: &[(u8, u8, u8)], bo_all_scales: bool) -> Vec<u8> {
    if bo_all_scales && !ladder.is_empty() {
        return vec![0, 1, 2, 3];
    }
    let mut mask = 0u8;
    for &(ext, scale, quant) in ladder {
        if (ext, quant) == (0, 0) {
            mask |= 1u8 << scale;
        }
    }
    (0..4u8).filter(|&s| (mask & (1u8 << s)) != 0).collect()
}

/// The saved planes that the frame may reuse: per plane, each reference
/// position whose saved parameters enable that plane, with its saved
/// `ccso_blk` flags when `sb_reuse_ccso` may load them, and the unique
/// non-band-only triples required by those references.
struct Reused {
    sources: Vec<ReuseSource>,
    triples: Vec<(u8, u8, u8)>,
    collect_bands: bool,
}

/// One saved plane of a reference that a plane may reuse.
struct ReuseSource {
    plane: usize,
    ref_index: u32,
    saved: CcsoPlaneParams,
    /// Its `ccso_blk` flags, when `sb_reuse_ccso` may load them.
    on: Option<Vec<bool>>,
}

impl Reused {
    /// `(ccso_ref_idx, saved flags)` of each source of `plane` whose flags
    /// `sb_reuse_ccso` may load.
    fn blocks(&self, plane: usize) -> impl Iterator<Item = (u32, &[bool])> {
        self.sources
            .iter()
            .filter(move |source| source.plane == plane)
            .filter_map(|source| Some((source.ref_index, source.on.as_deref()?)))
    }
}

/// The fixed offsets and header bits of a reused plane.
type FixedParams<'a> = Option<(&'a [(u8, i32)], Bits)>;

/// The `ccso_ref_idx` bits of an inter frame (§ 5.18.7.12).
fn ref_index_bits(input: &CcsoInput<'_>) -> u32 {
    let num_refs = input
        .core
        .inter
        .as_ref()
        .map_or(0, |inter| inter.ref_frame_idx.len() as u32);
    if num_refs > 1 {
        u32::BITS - (num_refs - 1).leading_zeros()
    } else {
        0
    }
}

/// The [`Reused`] sources of a regular inter frame with `ccso_reuse`; empty
/// for intra or switch frames, or without it. When `input.fast` is true,
/// keeps only the closest/primary reusable reference per plane.
fn reuse_sources(input: &CcsoInput<'_>, planes: usize) -> Result<Reused> {
    let mut reused = Reused {
        sources: Vec::new(),
        triples: Vec::new(),
        collect_bands: false,
    };
    if input.core.frame_type != Some(FrameType::Inter) {
        return Ok(reused);
    }
    let (Some(refs), Some(inter)) = (input.reuse, input.core.inter.as_ref()) else {
        return Ok(reused);
    };
    let cur_oh = input.core.order_hint;
    let view = refs.header_view();
    for plane in 0..planes {
        let mut candidates = Vec::new();
        for (index, &slot) in inter.ref_frame_idx.iter().enumerate() {
            if !refs.ccso_is_reusable(input.core, slot, plane, false) {
                continue;
            }
            let Some(saved) = refs.ccso_params(slot) else {
                continue;
            };
            let saved = saved.planes[plane];
            let index_u32 = u32::try_from(index).map_err(|_| Error::Unsupported {
                what: "a reference index above u32",
            })?;
            let on = input
                .reuse_blocks
                .then(|| refs.ccso_saved_blocks(input.core, index_u32, plane))
                .flatten()
                .map(|blocks| blocks.iter().map(|&value| value != 0).collect());
            let dist = cur_oh
                .zip(view.valid_facts(slot as usize).map(|f| f.order_hint))
                .map_or(u32::MAX, |(c, r)| c.abs_diff(r));
            candidates.push(((dist, index), index_u32, saved, on));
        }
        if input.fast {
            if let Some((_, ref_index, saved, on)) = candidates.into_iter().min_by_key(|c| c.0) {
                add_reused_entry(&mut reused, plane, ref_index, saved, on);
            }
        } else {
            for (_, ref_index, saved, on) in candidates {
                add_reused_entry(&mut reused, plane, ref_index, saved, on);
            }
        }
    }
    Ok(reused)
}

fn add_reused_entry(
    reused: &mut Reused,
    plane: usize,
    ref_index: u32,
    saved: CcsoPlaneParams,
    on: Option<Vec<bool>>,
) {
    if saved.ccso_bo_only == Some(true) {
        reused.collect_bands = true;
    } else {
        let triple = (
            saved.ccso_ext_filter.unwrap_or(0),
            saved.ccso_scale_idx.unwrap_or(0),
            saved.ccso_quant_idx.unwrap_or(0),
        );
        if !reused.triples.contains(&triple) {
            reused.triples.push(triple);
        }
    }
    reused.sources.push(ReuseSource {
        plane,
        ref_index,
        saved,
        on,
    });
}

/// The cost of reusing each saved plane of `reused` on `plane`: its fixed
/// parameters and offsets, `ccso_blk` per unit, and the reuse header bits.
/// Groups sources sharing the same folded statistics variant to fold once.
#[inline(never)]
fn reuse_choices(
    input: &CcsoInput<'_>,
    (plane, cdfs, grid): (usize, &BlkCdfs, CcsoGrid),
    (reused, reused_idx): (&Reused, &[usize]),
    (triples, rows): (&[(u8, u8, u8)], &[UnitRow]),
    unit_weights: Option<&[u32]>,
    scratch: &mut CcsoScratch,
) -> Result<Vec<PlaneChoice>> {
    let index_bits = ref_index_bits(input);
    let mut entries: Vec<(Variant, &ReuseSource)> = reused
        .sources
        .iter()
        .zip(reused_idx)
        .filter(|(s, _)| s.plane == plane)
        .map(|(source, &cand_idx)| {
            let saved = source.saved;
            let bo_only = saved.ccso_bo_only == Some(true);
            let variant = Variant {
                candidate: cand_idx,
                ext: if bo_only {
                    0
                } else {
                    saved.ccso_ext_filter.unwrap_or(0)
                },
                scale: saved.ccso_scale_idx.unwrap_or(0),
                quant: if bo_only {
                    0
                } else {
                    saved.ccso_quant_idx.unwrap_or(0)
                },
                bo_only,
                edge_clf: saved.ccso_edge_clf == Some(true),
                band_log2: saved.ccso_max_band_log2.unwrap_or(0),
            };
            (variant, source)
        })
        .collect();
    crate::sort_small_by_key(&mut entries, |&(v, s)| {
        (v.bo_only, v.candidate, v.edge_clf, v.band_log2, s.ref_index)
    });

    let mut choices = Vec::new();
    let mut merged = Vec::new();
    let mut last_fold_key: Option<(bool, usize, bool, u8)> = None;
    for (variant, source) in entries {
        let fold_key = (
            variant.bo_only,
            variant.candidate,
            variant.edge_clf,
            variant.band_log2,
        );
        if last_fold_key != Some(fold_key) {
            fold_variant(
                rows,
                (plane, grid.cols, triples.len()),
                variant,
                &mut merged,
            );
            last_fold_key = Some(fold_key);
        }
        let saved = source.saved;
        let offsets: Vec<(u8, i32)> = saved
            .ccso_offset_idx
            .iter()
            .map(|&index| (index, ccso_offset(index, variant.scale).unwrap_or(0)))
            .collect();
        if offsets.len() != variant.classes() {
            continue;
        }
        let bits = Bits::whole(1 + 2 + index_bits);
        for flags in core::iter::once(None).chain(source.on.as_deref().map(Some)) {
            let mut choice = evaluate_fixed(
                input,
                (plane, cdfs, grid.cols),
                &merged,
                variant,
                unit_weights,
                (Some((&offsets, bits)), flags),
                scratch,
            )?;
            choice.params.reuse_ccso = true;
            choice.params.sb_reuse_ccso = flags.is_some();
            choice.params.ccso_ref_idx = Some(source.ref_index);
            choices.push(choice);
        }
    }
    Ok(choices)
}

#[cfg(test)]
thread_local! {
    /// Test hook: every CCSO plane codes the cheapest band offsets of more
    /// than 8 bands that the search allows.
    pub(crate) static FORCE_WIDE_BANDS: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Test hook: every CCSO plane that can reuse a reference's saved
    /// parameters codes the cheapest such reuse, whatever its cost.
    pub(crate) static FORCE_REUSE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether [`FORCE_REUSE`] is set on this thread.
fn forced_reuse() -> bool {
    #[cfg(test)]
    {
        FORCE_REUSE.with(core::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Whether [`FORCE_WIDE_BANDS`] is set on this thread.
fn forced() -> bool {
    #[cfg(test)]
    {
        FORCE_WIDE_BANDS.with(core::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// The first `count` triples: the bit-depth and qindex-aware ladder (always
/// starting with `(0, 0, 0)`), then the remaining triples of `ccso_ext_filter`
/// `0..=6`, `ccso_scale_idx` `0..=3` and `ccso_quant_idx` `0..=3`.
fn ladder(count: usize, bit_depth: u32, qindex_8bit: u32) -> Vec<(u8, u8, u8)> {
    let head = if bit_depth >= 10 {
        LADDER_10BIT
    } else if qindex_8bit >= 160 {
        LADDER_8BIT_HI
    } else {
        LADDER_8BIT
    };
    let rest = (0..7u8)
        .flat_map(|ext| {
            (0..4u8).flat_map(move |scale| (0..4u8).map(move |quant| (ext, scale, quant)))
        })
        .filter(|entry| !head.contains(entry));
    head.into_iter().chain(rest).take(count).collect()
}

/// Every variant of the ladder: edge+band variants (with `edge_clf = false`,
/// and `edge_clf = true` when `!fast && quant_step != 0`), plus band-only
/// variants (enabled even when `fast` up to `bo_band_log2`).
#[cfg(test)]
fn variants(
    ladder: &[(u8, u8, u8)],
    bo_band_log2: u8,
    fast: bool,
    bo_all_scales: bool,
) -> Vec<Variant> {
    let mut out = Vec::with_capacity(ladder.len() * 12);
    for (candidate, &(ext, scale, quant)) in ladder.iter().enumerate() {
        let edge = !fast && ccso_quant_step(scale, quant) != 0;
        for band_log2 in 0..4u8 {
            out.push(Variant {
                candidate,
                ext,
                scale,
                quant,
                bo_only: false,
                edge_clf: false,
                band_log2,
            });
            if edge {
                out.push(Variant {
                    candidate,
                    ext,
                    scale,
                    quant,
                    bo_only: false,
                    edge_clf: true,
                    band_log2,
                });
            }
        }
    }
    let max_bo = if fast {
        bo_band_log2.min(3)
    } else {
        bo_band_log2
    };
    for scale in active_bo_scales(ladder, bo_all_scales) {
        for band_log2 in 0..=max_bo {
            out.push(Variant {
                candidate: 0,
                ext: 0,
                scale,
                quant: 0,
                bo_only: true,
                edge_clf: false,
                band_log2,
            });
        }
    }
    out
}

/// Copies the 64-band unit statistics (`BO_BANDS` bins per unit) for `plane`
/// in raster order.
fn fold_bands_base(rows: &[UnitRow], (plane, cols): (usize, usize), out: &mut Vec<(i64, u32)>) {
    out.clear();
    out.reserve(rows.len() * cols * BO_BANDS);
    let start = plane * cols;
    for (_, bands) in rows {
        for unit in &bands[start..start + cols] {
            for (&sum, &count) in unit.sum.iter().zip(&unit.count) {
                out.push((sum, count));
            }
        }
    }
}

/// Halves adjacent band pairs in-place across every `(unit, edge)` row.
fn halve_bands(buf: &mut Vec<(i64, u32)>) {
    let next = buf.len() / 2;
    for i in 0..next {
        buf[i] = (
            buf[2 * i].0 + buf[2 * i + 1].0,
            buf[2 * i].1 + buf[2 * i + 1].1,
        );
    }
    buf.truncate(next);
}

/// Copies the 72-class (`9` edges × `8` bands) unit statistics of `candidate`
/// for `plane` in raster order.
fn fold_edge_base(
    rows: &[UnitRow],
    (plane, cols, candidates): (usize, usize, usize),
    candidate: usize,
    out: &mut Vec<(i64, u32)>,
) {
    const EDGES: usize = EDGE_CLASSES * EDGE_CLASSES;
    out.clear();
    out.reserve(rows.len() * cols * EDGES * 8);
    let start = (plane * candidates + candidate) * cols;
    for (row, _) in rows {
        for unit in &row[start..start + cols] {
            for (&sum, &count) in unit.sum.iter().zip(&unit.count) {
                out.push((sum, count));
            }
        }
    }
}

/// Collapses `9` edge classes `(0..3, 0..3)` into `4` classes `(0..2, 0..2)`
/// for `band_log2`.
fn collapse_edges_to_4(src_edge9: &[(i64, u32)], band_log2: u8, dst_edge4: &mut Vec<(i64, u32)>) {
    let bands = 1usize << band_log2;
    let src_stride = EDGE_CLASSES * EDGE_CLASSES * bands;
    let dst_stride = 4 * bands;
    dst_edge4.clear();
    dst_edge4.resize((src_edge9.len() / src_stride) * dst_stride, (0, 0));
    for (src_unit, dst_unit) in src_edge9
        .chunks_exact(src_stride)
        .zip(dst_edge4.chunks_exact_mut(dst_stride))
    {
        for pair in 0..(EDGE_CLASSES * EDGE_CLASSES) {
            let dst_edge =
                ((pair / EDGE_CLASSES).min(1) * 2 + (pair % EDGE_CLASSES).min(1)) * bands;
            for band in 0..bands {
                let s = src_unit[pair * bands + band];
                let d = &mut dst_unit[dst_edge + band];
                d.0 += s.0;
                d.1 += s.1;
            }
        }
    }
}

/// Folds `rows` into coded-class sums/counts for a single arbitrary `variant`.
fn fold_variant(
    rows: &[UnitRow],
    (plane, cols, candidates): (usize, usize, usize),
    variant: Variant,
    out: &mut Vec<(i64, u32)>,
) {
    if variant.bo_only {
        fold_bands_base(rows, (plane, cols), out);
        for _ in variant.band_log2..6 {
            halve_bands(out);
        }
    } else {
        fold_edge_base(rows, (plane, cols, candidates), variant.candidate, out);
        for _ in variant.band_log2..3 {
            halve_bands(out);
        }
        if variant.edge_clf {
            let mut edge4 = Vec::new();
            collapse_edges_to_4(out, variant.band_log2, &mut edge4);
            *out = edge4;
        }
    }
}

#[inline(never)]
fn min_unit_dist(
    merged: &[(i64, u32)],
    classes: usize,
    scale: u8,
    unit_weights: Option<&[u32]>,
) -> i64 {
    let offsets: [i32; OFFSET_INDICES as usize] =
        core::array::from_fn(|i| ccso_offset(i as u8, scale).unwrap_or(0));
    merged
        .chunks_exact(classes)
        .enumerate()
        .map(|(u, unit)| {
            let raw = unit
                .iter()
                .filter(|&&(_, count)| count > 0)
                .map(|&(sum, count)| {
                    offsets.iter().fold(0i64, |best, &off| {
                        best.min(offset_delta(sum, u64::from(count), off))
                    })
                })
                .sum::<i64>()
                .min(0);
            unit_weights.map_or(raw, |ws| scale_i64_q8(raw, ws[u]))
        })
        .sum()
}

fn base_header_bits(input: &CcsoInput<'_>, variant: Variant) -> Bits {
    let reuse = if input.core.frame_type == Some(FrameType::Inter) {
        2
    } else {
        0
    };
    let fields = if variant.bo_only {
        1 + 2 + 3
    } else {
        1 + 2 + 2 + 3 + u32::from(ccso_quant_step(variant.scale, variant.quant) != 0) + 2
    };
    Bits::whole(1 + reuse + fields)
}

#[inline(never)]
fn evaluate_fresh(
    input: &CcsoInput<'_>,
    (plane, cdfs, grid_cols): (usize, &BlkCdfs, usize),
    merged: &[(i64, u32)],
    variant: Variant,
    unit_weights: Option<&[u32]>,
    cutoff: Option<i128>,
    scratch: &mut CcsoScratch,
) -> Result<EvalOutcome> {
    #[cfg(test)]
    super::record_trial(input.trial_counts, |c| &c.ccso_variants);
    let classes = variant.classes();
    if let Some(limit) = cutoff {
        let min_hdr = base_header_bits(input, variant) + Bits::whole(classes as u32);
        let lb = rd(
            min_unit_dist(merged, classes, variant.scale, unit_weights),
            min_hdr,
            input.lambdas[plane],
        );
        if lb >= limit {
            return Ok(EvalOutcome::Pruned(lb));
        }
    }
    let choice = evaluate_fixed(
        input,
        (plane, cdfs, grid_cols),
        merged,
        variant,
        unit_weights,
        (None, None),
        scratch,
    )?;
    Ok(EvalOutcome::Evaluated(choice))
}

#[inline(never)]
fn unit_offset_delta(unit: &[(i64, u32)], offsets: &[(u8, i32)], weight: Option<u32>) -> i64 {
    let raw: i64 = unit
        .iter()
        .zip(offsets)
        .map(|(&(sum, count), &(_, off))| offset_delta(sum, u64::from(count), off))
        .sum();
    weight.map_or(raw, |w| scale_i64_q8(raw, w))
}

/// The cost, parameters and unit flags of `variant` on `plane`, whose units
/// hold the coded-class sums `merged`: with `fixed`, its offsets and header
/// bits; with `flags`, the unit flags, which then cost no bits.
#[inline(never)]
fn evaluate_fixed(
    input: &CcsoInput<'_>,
    (plane, cdfs, grid_cols): (usize, &BlkCdfs, usize),
    merged: &[(i64, u32)],
    variant: Variant,
    unit_weights: Option<&[u32]>,
    (fixed, flags): (FixedParams<'_>, Option<&[bool]>),
    scratch: &mut CcsoScratch,
) -> Result<PlaneChoice> {
    let lambda = input.lambdas[plane];
    let ext_filter = if variant.bo_only { 0 } else { variant.ext };
    let quant = if variant.bo_only { 0 } else { variant.quant };
    let scale = variant.scale;
    let classes = variant.classes();

    let pack_offsets = |offsets: &[(u8, i32)]| -> Result<CcsoOffsets> {
        CcsoOffsets::from_iter_checked(offsets.iter().map(|&(index, _)| index)).ok_or(
            Error::Unsupported {
                what: "more CCSO offsets than a plane codes",
            },
        )
    };
    let (cost, ccso_offset_idx, on) = if let (Some((fixed_offsets, header)), Some(fixed_on)) =
        (fixed, flags)
    {
        let distortion: i64 = merged
            .chunks_exact(classes)
            .enumerate()
            .filter(|&(u, _)| fixed_on[u])
            .map(|(u, unit)| unit_offset_delta(unit, fixed_offsets, unit_weights.map(|ws| ws[u])))
            .sum();
        (
            rd(distortion, header, lambda),
            pack_offsets(fixed_offsets)?,
            fixed_on.to_vec(),
        )
    } else {
        let unit_count = merged.len() / classes;
        scratch.on.clear();
        if let Some(flags) = flags {
            scratch.on.extend_from_slice(flags);
        } else {
            scratch.on.resize(unit_count, true);
        }
        let mut best_cost = i128::MAX;
        for _ in 0..if flags.is_some() { 1 } else { 2 } {
            scratch.totals.clear();
            scratch.totals.resize(classes, (0i64, 0u64));
            for (u, unit) in merged
                .chunks_exact(classes)
                .enumerate()
                .filter(|&(u, _)| scratch.on[u])
            {
                if let Some(ws) = unit_weights {
                    let w = ws[u];
                    for (total, &(sum, count)) in scratch.totals.iter_mut().zip(unit) {
                        total.0 += scale_i64_q8(sum, w);
                        total.1 += scale_u64_q8(u64::from(count), w);
                    }
                } else {
                    for (total, &(sum, count)) in scratch.totals.iter_mut().zip(unit) {
                        total.0 += sum;
                        total.1 += u64::from(count);
                    }
                }
            }
            scratch.offsets.clear();
            if let Some((offsets, _)) = fixed {
                scratch.offsets.extend_from_slice(offsets);
            } else {
                for &(sum, count) in &scratch.totals {
                    let pick = (0..OFFSET_INDICES)
                        .filter_map(|index| Some((index, ccso_offset(index, scale)?)))
                        .min_by_key(|&(index, offset)| {
                            rd(
                                offset_delta(sum, count, offset),
                                unary_cost(u32::from(index), 7),
                                lambda,
                            )
                        })
                        .unwrap_or((0, 0));
                    scratch.offsets.push(pick);
                }
            }
            scratch.deltas.clear();
            for (u, unit) in merged.chunks_exact(classes).enumerate() {
                scratch.deltas.push(unit_offset_delta(
                    unit,
                    &scratch.offsets,
                    unit_weights.map(|ws| ws[u]),
                ));
            }
            let flag_bits = if let Some(flags) = flags {
                scratch.next_flags.clear();
                scratch.next_flags.extend_from_slice(flags);
                Bits::default()
            } else {
                decide(
                    (plane, cdfs, grid_cols),
                    &scratch.deltas,
                    lambda,
                    &mut scratch.tiles,
                    &mut scratch.next_flags,
                )?
            };
            let header = fixed.map_or_else(
                || header_bits(input, variant, &scratch.offsets),
                |(_, bits)| bits,
            );
            let distortion = scratch
                .deltas
                .iter()
                .zip(&scratch.next_flags)
                .filter_map(|(&delta, &on)| on.then_some(delta))
                .sum();
            best_cost = rd(distortion, header + flag_bits, lambda);
            let unchanged =
                scratch.next_flags == scratch.on || !scratch.next_flags.iter().any(|&f| f);
            core::mem::swap(&mut scratch.on, &mut scratch.next_flags);
            if unchanged {
                break;
            }
        }
        (
            best_cost,
            pack_offsets(&scratch.offsets)?,
            scratch.on.clone(),
        )
    };
    let coded = |value: u8| Some(if variant.bo_only { 0 } else { value });
    Ok(PlaneChoice {
        params: CcsoPlaneParams {
            ccso_planes: true,
            ccso_bo_only: Some(variant.bo_only),
            ccso_scale_idx: Some(scale),
            ccso_quant_idx: coded(quant),
            ccso_ext_filter: coded(ext_filter),
            ccso_edge_clf: Some(variant.edge_clf),
            ccso_max_band_log2: Some(variant.band_log2),
            ccso_offset_idx,
            ..CcsoPlaneParams::default()
        },
        on,
        cost,
    })
}

/// The § 5.18.7.12 bits of a plane coded with `variant` and `offsets`.
fn header_bits(input: &CcsoInput<'_>, variant: Variant, offsets: &[(u8, i32)]) -> Bits {
    base_header_bits(input, variant)
        + offsets
            .iter()
            .map(|&(index, _)| unary_cost(u32::from(index), 7))
            .sum()
}

/// Turns each unit of `plane` on when its squared-error change `deltas`
/// pays for the `ccso_blk` rate of the CDF as it adapts in coding order.
/// Writes the flags in raster order into `on` and returns their bits.
fn decide(
    (plane, cdfs, grid_cols): (usize, &BlkCdfs, usize),
    deltas: &[i64],
    lambda: Lambda,
    tiles: &mut [(CcsoBlockMap, Vec<(usize, usize)>)],
    on: &mut Vec<bool>,
) -> Result<Bits> {
    on.clear();
    on.resize(deltas.len(), false);
    let mut bits = Bits::default();
    for (map, units) in tiles.iter_mut() {
        map.clear_plane(plane);
        let mut rows = *cdfs;
        for &unit in &*units {
            let (Some(ctx), Some(&delta)) = (
                map.ctx(plane, unit),
                deltas.get(unit.0 * grid_cols + unit.1),
            ) else {
                continue;
            };
            let row = rows.get_mut(ctx).ok_or(Error::Unsupported {
                what: "a ccso_blk context without a CDF",
            })?;
            let (off, on_bits) = (symbol_cost(row, 0), symbol_cost(row, 1));
            let take = rd(delta, on_bits, lambda) < rd(0, off, lambda);
            adapt_cdf_u16(row, Symbol::new(u8::from(take))).map_err(coding("ccso_blk CDF"))?;
            map.set(plane, unit, take).map_err(coding("ccso map"))?;
            on[unit.0 * grid_cols + unit.1] = take;
            bits += if take { on_bits } else { off };
        }
    }
    Ok(bits)
}

/// The frame sums and counts of the coded classes of `plane` under `params`.
#[cfg(test)]
pub(super) fn class_sums(
    input: &CcsoInput<'_>,
    plane: usize,
    params: &CcsoPlaneParams,
) -> Result<Vec<(i64, u32)>> {
    let grid = CcsoGrid::new(input.seq, input.core).map_err(coding("ccso grid"))?;
    let entry = (
        params.ccso_ext_filter.unwrap_or(0),
        params.ccso_scale_idx.unwrap_or(0),
        params.ccso_quant_idx.unwrap_or(0),
    );
    let bo_only = params.ccso_bo_only == Some(true);
    let variant = Variant {
        candidate: 0,
        ext: if bo_only { 0 } else { entry.0 },
        scale: entry.1,
        quant: if bo_only { 0 } else { entry.2 },
        bo_only,
        edge_clf: params.ccso_edge_clf == Some(true),
        band_log2: params.ccso_max_band_log2.unwrap_or(0),
    };
    let classes = variant.classes();
    let mut sums = vec![(0, 0); classes];
    let mut merged = Vec::new();
    for row in 0..grid.rows {
        let collect_bands = variant.bo_only;
        let (frames, core) = (input.frames, input.core);
        let stats = frames.ccso_stats(core, (grid, row), (plane + 1, collect_bands), &[entry])?;
        fold_variant(&[stats], (plane, grid.cols, 1), variant, &mut merged);
        for (i, &(s, c)) in merged.iter().enumerate() {
            sums[i % classes].0 += s;
            sums[i % classes].1 += c;
        }
    }
    Ok(sums)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, RateControlMode};
    use crate::frame::SourceFrame;
    use crate::intra_frame::IntraFrameCoder;
    use crate::preset::{Levels, PresetParams};
    use crate::test_support::{
        assert_same_samples, avm_decode, decode, recon_bytes, required_avm_decoder,
    };
    use splot_recon::{BitDepth, PixelFormat};

    #[test]
    fn bo_all_scales_emits_all_four_scales_without_duplicates() {
        for (count, bo_log2) in [(1, 3), (8, 3), (8, 6), (112, 6)] {
            let entries = ladder(count, 8, 128);
            let off = variants(&entries, bo_log2, false, false);
            let on = variants(&entries, bo_log2, false, true);
            let bo_pairs = |list: &[Variant]| -> Vec<(u8, u8)> {
                list.iter()
                    .filter(|v| v.bo_only)
                    .map(|v| (v.scale, v.band_log2))
                    .collect()
            };
            let on_bo = bo_pairs(&on);
            assert_eq!(on_bo.len(), 4 * usize::from(bo_log2 + 1));
            for scale in 0..4u8 {
                for band in 0..=bo_log2 {
                    assert_eq!(
                        on_bo.iter().filter(|&&p| p == (scale, band)).count(),
                        1,
                        "count={count} bo_log2={bo_log2} scale={scale} band={band}"
                    );
                }
            }
            if count <= 8 {
                assert!(bo_pairs(&off).iter().all(|&(scale, _)| scale == 0));
            } else {
                assert_eq!(bo_pairs(&off).len(), on_bo.len());
            }
        }
        let fast_on = variants(&ladder(1, 8, 128), 6, true, true);
        let fast_bo: Vec<_> = fast_on.iter().filter(|v| v.bo_only).collect();
        assert_eq!(fast_bo.len(), 16);
        assert!(fast_bo.iter().all(|v| v.band_log2 <= 3));
        for (bits, q8) in [(10, 150), (8, 200)] {
            let l = ladder(4, bits, q8);
            assert_eq!(l[0], (0, 0, 0));
            assert!(l[1..].iter().any(|&(_, scale, _)| scale >= 1));
        }
    }

    fn test_ten_bit_frame(config: &Config) -> SourceFrame {
        let sizes = config.plane_sizes().unwrap();
        let planes = core::array::from_fn(|p| {
            let s = sizes[p];
            let mut out = vec![0u16; s.width() * s.height()];
            for y in 0..s.height() {
                for x in 0..s.width() {
                    let stripe = if ((x + y) / 4) % 2 == 0 { 120u16 } else { 880 };
                    let bias = if p == 0 {
                        (y as u16 * 3) & 63
                    } else {
                        ((x + y) as u16 * 5) & 127
                    };
                    out[y * s.width() + x] = (stripe + bias).min(1023);
                }
            }
            out
        });
        SourceFrame::new(config, 0, planes).unwrap()
    }

    fn test_sequence_header(temporal_unit: &[u8]) -> SequenceHeader {
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(temporal_unit);
        let seq_payload = parsed
            .obus
            .iter()
            .find(|o| o.header.obu_type == splot_core::types::ObuType::SequenceHeader)
            .unwrap()
            .payload;
        let mut seq_r =
            splot_core::bitio::BitReader::new(seq_payload, splot_core::span::ByteOffset::new(0));
        splot_core::headers::sequence::parse_sequence_header(&mut seq_r).unwrap()
    }

    fn bo_all_scales_stream(
        threads: usize,
        bo_all_scales: bool,
    ) -> (Vec<Vec<u8>>, Vec<u8>, Vec<CcsoPlaneParams>) {
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            ccso_candidates: 1,
            ccso_bo_band_log2: 3,
            ccso_bo_all_scales: bo_all_scales,
            cdef_strengths: 0,
            wiener_ns: 0,
            wiener_ns_chroma: 0,
            gdf_candidates: 0,
            fast_filter_search: Levels::all(0),
            ..*crate::test_support::tool_row(8)
        }));
        let mut config = Config::new(128, 128);
        config.bit_depth = BitDepth::Ten;
        config.chroma = PixelFormat::Yuv420;
        config.rate_control = RateControlMode::ConstantQp { qp: 240 };
        config.threads = splot_parallel::ThreadCount::from(threads);
        let frame = test_ten_bit_frame(&config);
        let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        let plan = crate::gop::plan(0, config.keyint);
        let coded = coder.encode_frame(&frame, &plan, 240).unwrap();
        let seq = test_sequence_header(&coded.temporal_unit);
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(&coded.temporal_unit);
        let zero = splot_core::span::ByteOffset::new(0);
        let key_payload = parsed
            .obus
            .iter()
            .find(|o| o.header.obu_type == splot_core::types::ObuType::ClosedLoopKey)
            .unwrap()
            .payload;
        let mut fh_r = splot_core::bitio::BitReader::new(key_payload, zero);
        assert_eq!(fh_r.read_bit().unwrap(), 1);
        let core = splot_core::headers::frame::parse_frame_header_core(
            &mut fh_r,
            &splot_core::headers::frame::FrameHeaderParseInput {
                obu_type: splot_core::types::ObuType::ClosedLoopKey,
                obu_mlayer_id: splot_core::types::EmbeddedLayerId::BASE,
                obu_tlayer_id: splot_core::types::TemporalLayerId::BASE,
                first_picture_in_tu: true,
                active_sequence: Some(&seq),
                mfh_record: None,
                reference_state: None,
            },
        )
        .unwrap();
        let ccso = core
            .ccso_params
            .as_ref()
            .map_or_else(Vec::new, |c| c.planes.clone());
        let recon = recon_bytes(&coded, config.bit_depth);
        (vec![coded.temporal_unit], recon, ccso)
    }

    #[test]
    fn ccso_bo_all_scales_selects_higher_scale_and_decodes_bit_exact() {
        let (_, _, off_ccso) = bo_all_scales_stream(1, false);
        assert!(
            off_ccso.iter().all(|p| !p.ccso_planes
                || p.ccso_bo_only != Some(true)
                || p.ccso_scale_idx == Some(0)),
            "default at ccso_candidates=1 can only pick scale 0 in band-only mode: {off_ccso:?}"
        );
        let (units, recon, on_ccso) = bo_all_scales_stream(1, true);
        assert!(
            on_ccso.iter().any(|p| p.ccso_planes
                && p.ccso_bo_only == Some(true)
                && p.ccso_scale_idx > Some(0)),
            "expected band-only scale_idx > 0 with ccso_bo_all_scales: {on_ccso:?}"
        );
        assert_same_samples(&decode(&units.concat()), &recon, "ccso bo-all-scales");
        assert_eq!(
            bo_all_scales_stream(2, true).0,
            units,
            "2-thread determinism"
        );
    }

    #[test]
    #[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
    fn avm_decodes_ccso_bo_all_scales_like_splot() {
        let avmdec = required_avm_decoder();
        let (units, recon, on_ccso) = bo_all_scales_stream(1, true);
        assert!(
            on_ccso.iter().any(|p| p.ccso_planes
                && p.ccso_bo_only == Some(true)
                && p.ccso_scale_idx > Some(0)),
            "{on_ccso:?}"
        );
        let avm = avm_decode(&avmdec, &units, (128, 128), BitDepth::Ten, "ccso-bo-scales");
        assert!(avm == recon, "ccso bo-all-scales: AVM output differs");
    }

    #[test]
    fn stage2_shortlist_index_zero_is_preserved_in_sb_reuse() {
        let mut config = Config::new(128, 128);
        config.bit_depth = BitDepth::Ten;
        config.chroma = PixelFormat::Yuv420;
        config.rate_control = RateControlMode::ConstantQp { qp: 100 };
        let preset = Box::leak(Box::new(PresetParams {
            ccso_candidates: 0,
            cdef_strengths: 0,
            wiener_ns: 0,
            wiener_ns_chroma: 0,
            gdf_candidates: 0,
            ..*crate::test_support::tool_row(8)
        }));
        let frame = test_ten_bit_frame(&config);
        let coded = IntraFrameCoder::with_preset(&config, preset)
            .unwrap()
            .code_planned(&frame, &crate::gop::plan(0, config.keyint), 100)
            .unwrap();
        let seq = test_sequence_header(&coded.temporal_unit);
        let (_, start, ..) = *coded.reference.unwrap();
        let filters = crate::headers::FrameFilterParams {
            ccso: [placeholder_plane(); 3],
            ..crate::headers::FrameFilterParams::default()
        };
        let core = crate::headers::build_key_frame_header(
            &seq,
            100,
            0,
            &filters,
            crate::headers::KeyFrameTxParams::default(),
            &crate::headers::FrameTiles::default(),
        )
        .unwrap();
        let grid = CcsoGrid::new(&seq, &core).unwrap();
        let units = grid.rows * grid.cols;
        assert!(units >= 1);
        let recon = crate::frame::by_depth!(map coded.recon, recon => recon.into_inner().unwrap());
        let padded = crate::padded_source::Source::new(
            &frame,
            config.chroma,
            config.width as usize + 8,
            config.height as usize + 8,
        );
        let recorder = crate::encoder_syntax::FilterRecorder::new(&seq, &core).unwrap();
        let tiles = (0..tile_count(&core)).map(|_| recon.tile()).collect();
        let frames = FilterFrames::new(&seq, &recorder, &padded, None, (&core, tiles)).unwrap();
        let lambda = Lambda::from_qindex(100, config.bit_depth).unwrap();
        let input = CcsoInput {
            seq: &seq,
            core: &core,
            start: &start,
            frames: &frames,
            lambdas: [lambda; 3],
            pool: None,
            reuse: None,
            reuse_blocks: true,
            fast: false,
            luma_only: false,
            trial_counts: None,
        };
        let cdfs = start.ccso_blk_cdfs(1).unwrap()[0];
        let mut state = PlaneSearch::new(cdfs);
        let mut scratch = CcsoScratch::new(&input).unwrap();

        let triples1 = [(0u8, 0u8, 0u8)];
        let mut s1 = crate::kernels::ccso::CcsoStats {
            sum: [0; crate::kernels::ccso::CLASSES],
            count: [0; crate::kernels::ccso::CLASSES],
        };
        s1.sum[0] = 8000;
        s1.count[0] = 800;
        let rows1: Vec<UnitRow> = (0..grid.rows)
            .map(|r| {
                let mut v = vec![s1.clone(); grid.cols];
                if r > 0 {
                    v.fill(crate::kernels::ccso::CcsoStats {
                        sum: [0; crate::kernels::ccso::CLASSES],
                        count: [0; crate::kernels::ccso::CLASSES],
                    });
                }
                (v, Vec::new())
            })
            .collect();
        evaluate_fresh_batch(
            &input,
            &rows1,
            (0, grid.cols),
            (&triples1, triples1.len(), true),
            None,
            &mut state,
            &mut scratch,
        )
        .unwrap();
        assert!(
            state
                .top_fresh
                .iter()
                .any(|&(v, _)| (v.candidate, v.ext, v.scale, v.quant) == (0, 0, 0, 0)),
            "stage1 candidate=0 missing from top_fresh: {:?}",
            state.top_fresh
        );

        let prev_top = state.top_fresh.clone();
        let stage2_triples = [(0u8, 0u8, 1u8)];
        let mut s2 = crate::kernels::ccso::CcsoStats {
            sum: [0; crate::kernels::ccso::CLASSES],
            count: [0; crate::kernels::ccso::CLASSES],
        };
        s2.sum[0] = 40000;
        s2.count[0] = 4000;
        let rows2: Vec<UnitRow> = (0..grid.rows)
            .map(|_| (vec![s2.clone(); grid.cols], Vec::new()))
            .collect();
        evaluate_fresh_batch(
            &input,
            &rows2,
            (0, grid.cols),
            (&stage2_triples, stage2_triples.len(), false),
            None,
            &mut state,
            &mut scratch,
        )
        .unwrap();
        let new_top = stage2_new_top(&prev_top, &state.top_fresh);
        assert!(
            new_top
                .iter()
                .any(|v| (v.candidate, v.ext, v.scale, v.quant) == (0, 0, 0, 1)),
            "stage2 candidate=0 aliased stage1 in top_fresh: prev={prev_top:?}, cur={:?}",
            state.top_fresh
        );

        let reused = Reused {
            sources: vec![ReuseSource {
                plane: 0,
                ref_index: 0,
                saved: placeholder_plane(),
                on: Some(vec![true; units]),
            }],
            triples: Vec::new(),
            collect_bands: false,
        };
        evaluate_sb_reuse_shortlist(
            &input,
            &rows2,
            (0, grid.cols, stage2_triples.len()),
            (&reused, &new_top),
            None,
            &mut state.reuse_choices,
            &mut scratch,
        )
        .unwrap();
        assert!(
            state.reuse_choices.iter().any(|c| c.params.sb_reuse_ccso
                && c.params.ccso_ext_filter == Some(0)
                && c.params.ccso_scale_idx == Some(0)
                && c.params.ccso_quant_idx == Some(1)),
            "stage2 candidate=0 missing from sb_reuse_ccso choices"
        );
    }
}
