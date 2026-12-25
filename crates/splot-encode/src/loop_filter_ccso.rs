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
use super::samples::FilterFrames;
use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;

use crate::kernels::ccso::{BO_CLASSES, CcsoStats, EDGE_CLASSES};
use crate::rd::{Bits, Lambda, symbol_cost, unary_cost};

/// `(ccso_ext_filter, ccso_scale_idx, ccso_quant_idx)` that the search tries
/// first, in order; [`ladder`] then adds every other triple of § 5.18.7.12.
const LADDER: [(u8, u8, u8); 8] = [
    (0, 0, 0),
    (1, 0, 0),
    (0, 0, 1),
    (1, 0, 1),
    (2, 0, 0),
    (3, 0, 0),
    (0, 1, 1),
    (1, 1, 1),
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
    pub(super) lambda: Lambda,
    pub(super) pool: Option<&'a WorkerPool>,
    /// The references whose saved parameters a plane may reuse, with
    /// `ccso_reuse` above `0`.
    pub(super) reuse: Option<&'a EncoderReferences>,
    /// With `reuse`, a plane may also take `sb_reuse_ccso`: the saved
    /// `ccso_blk` flags of a reference (`ccso_reuse` 2).
    pub(super) reuse_blocks: bool,
    /// When true (`fast_filter_search >= 2`), evaluate only the first ladder
    /// candidate without band-only or edge-classifier variants.
    pub(super) fast: bool,
    /// Leaves CCSO off in the chroma planes.
    pub(super) luma_only: bool,
    #[cfg(test)]
    pub(super) trial_counts: Option<&'a std::sync::Arc<super::TrialCounts>>,
}

/// The CCSO parameters of each plane and `ccso_blk` per plane and unit.
pub(super) type CcsoChoice = ([CcsoPlaneParams; 3], Vec<Vec<u8>>);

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
#[derive(Clone, Copy)]
struct Variant {
    candidate: usize,
    scale: u8,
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
struct PlaneChoice {
    params: CcsoPlaneParams,
    on: Vec<bool>,
    cost: i128,
}

/// `delta` squared error plus `bits` at `lambda`, scaled as [`crate::rd::RdCost`].
pub(super) fn rd(delta: i64, bits: Bits, lambda: Lambda) -> i128 {
    (i128::from(delta) << (16 + Bits::FRAC_BITS))
        + i128::from(lambda.sse_per_bit_q16()) * i128::from(bits.0)
}

/// The squared-error change of adding `offset` to `count` samples whose
/// errors sum to `sum`.
const fn offset_delta(sum: i64, count: u32, offset: i32) -> i64 {
    let offset = offset as i64;
    count as i64 * offset * offset - 2 * offset * sum
}

/// The CCSO choice of each plane, `candidates` ladder entries deep.
/// `bo_band_log2`, `3..=6`, is the largest `ccso_max_band_log2` of the band
/// offsets; when `bo_all_scales` is true, band-only mode evaluates all four
/// `ccso_scale_idx` values (`0..=3`, § 5.18.7.12) on the candidate-0 band stats.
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
    let ladder = &ladder(candidates);
    let planes = if input.luma_only || input.seq.general.chroma_format_idc.is_monochrome() {
        1
    } else {
        3
    };
    let wide = bo_band_log2 > 3;
    let rows = map_tiles(input.pool, (0..grid.rows).collect(), |row| {
        let (frames, core) = (input.frames, input.core);
        frames.ccso_stats(core, (grid, row), (planes, wide), ladder)
    })?;
    let reused = reuse_sources(input, grid, planes)?;
    let mut params: [CcsoPlaneParams; 3] = Default::default();
    let mut blocks = Vec::new();
    let variant_list = variants(ladder, bo_band_log2, input.fast, bo_all_scales);
    for plane in 0..planes {
        let layout = (plane, grid.cols, ladder.len());
        let cdfs: Vec<Vec<u16>> = (0..BLK_CONTEXTS)
            .map(|ctx| input.start.ccso_blk_cdf(plane, ctx))
            .collect::<core::result::Result<_, _>>()
            .map_err(coding("ccso_blk CDF"))?;
        let mut merged_buf = Vec::new();
        let mut best: Option<PlaneChoice> = None;
        for &variant in variant_list
            .iter()
            .filter(|variant| !forced() || variant.band_log2 > 3)
        {
            merge_into(&rows, layout, variant, &mut merged_buf);
            let choice = evaluate(
                input,
                (plane, &cdfs, grid.cols),
                &merged_buf,
                (ladder, variant),
                (None, None),
            )?;
            if best.as_ref().is_none_or(|best| choice.cost < best.cost) {
                best = Some(choice);
            }
        }
        let mut reuse = reuse_choices(input, (plane, &cdfs, grid), &reused)?;
        for (ref_index, on) in reused.blocks(plane) {
            for &variant in &variant_list {
                merge_into(&rows, layout, variant, &mut merged_buf);
                let mut choice = evaluate(
                    input,
                    (plane, &cdfs, grid.cols),
                    &merged_buf,
                    (ladder, variant),
                    (None, Some(on)),
                )?;
                choice.cost += rd(0, Bits::whole(ref_index_bits(input)), input.lambda);
                choice.params.sb_reuse_ccso = true;
                choice.params.ccso_ref_idx = Some(ref_index);
                reuse.push(choice);
            }
        }
        let force = forced_reuse() && !reuse.is_empty();
        if force {
            best = None;
        }
        for choice in reuse {
            if best.as_ref().is_none_or(|best| choice.cost < best.cost) {
                best = Some(choice);
            }
        }
        if let Some(choice) = best.filter(|choice| choice.cost < 0 || forced() || force) {
            params[plane] = choice.params;
            blocks.resize(plane + 1, Vec::new());
            blocks[plane] = choice.on.iter().map(|&on| u8::from(on)).collect();
        }
    }
    Ok((params, blocks))
}

/// The saved planes that the frame may reuse: per plane, each reference
/// position whose saved parameters enable that plane, with its saved
/// `ccso_blk` flags when `sb_reuse_ccso` may load them, and the unit
/// statistics of the reused triples (in [`FilterFrames::ccso_stats`] layout, one row
/// of tables per grid row) with their 64-band statistics.
struct Reused {
    sources: Vec<ReuseSource>,
    triples: Vec<(u8, u8, u8)>,
    rows: Vec<UnitRow>,
}

/// One saved plane of a reference that a plane may reuse.
struct ReuseSource {
    plane: usize,
    ref_index: u32,
    saved: CcsoPlaneParams,
    /// The index of its triple in [`Reused::triples`].
    triple: usize,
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
/// for intra or switch frames, or without it.
fn reuse_sources(input: &CcsoInput<'_>, grid: CcsoGrid, planes: usize) -> Result<Reused> {
    let mut reused = Reused {
        sources: Vec::new(),
        triples: Vec::new(),
        rows: Vec::new(),
    };
    if input.core.frame_type != Some(FrameType::Inter) {
        return Ok(reused);
    }
    let (Some(refs), Some(inter)) = (input.reuse, input.core.inter.as_ref()) else {
        return Ok(reused);
    };
    for (index, &slot) in inter.ref_frame_idx.iter().enumerate() {
        let Some(saved) = refs.ccso_params(slot) else {
            continue;
        };
        for (plane, saved) in saved.planes.iter().enumerate().take(planes) {
            if !refs.ccso_is_reusable(input.core, slot, plane, false) {
                continue;
            }
            let triple = (
                saved.ccso_ext_filter.unwrap_or(0),
                saved.ccso_scale_idx.unwrap_or(0),
                saved.ccso_quant_idx.unwrap_or(0),
            );
            let position = reused
                .triples
                .iter()
                .position(|&t| t == triple)
                .unwrap_or_else(|| {
                    reused.triples.push(triple);
                    reused.triples.len() - 1
                });
            let index = u32::try_from(index).map_err(|_| Error::Unsupported {
                what: "a reference index above u32",
            })?;
            let on = input
                .reuse_blocks
                .then(|| refs.ccso_saved_blocks(input.core, index, plane))
                .flatten()
                .map(|blocks| blocks.iter().map(|&value| value != 0).collect());
            reused.sources.push(ReuseSource {
                plane,
                ref_index: index,
                saved: *saved,
                triple: position,
                on,
            });
        }
    }
    if !reused.sources.is_empty() {
        let triples = &reused.triples;
        reused.rows = map_tiles(input.pool, (0..grid.rows).collect(), |row| {
            let (frames, core) = (input.frames, input.core);
            frames.ccso_stats(core, (grid, row), (planes, true), triples)
        })?;
    }
    Ok(reused)
}

/// The cost of reusing each saved plane of `reused` on `plane`: its fixed
/// parameters and offsets, `ccso_blk` per unit, and the reuse header bits.
fn reuse_choices(
    input: &CcsoInput<'_>,
    (plane, cdfs, grid): (usize, &[Vec<u16>], CcsoGrid),
    reused: &Reused,
) -> Result<Vec<PlaneChoice>> {
    let index_bits = ref_index_bits(input);
    let mut choices = Vec::new();
    let mut merged = Vec::new();
    for source in &reused.sources {
        let (ref_index, saved, triple) = (source.ref_index, source.saved, source.triple);
        if source.plane != plane {
            continue;
        }
        let band_log2 = saved.ccso_max_band_log2.unwrap_or(0);
        let scale = saved.ccso_scale_idx.unwrap_or(0);
        let variant = Variant {
            candidate: triple,
            scale,
            bo_only: saved.ccso_bo_only == Some(true),
            edge_clf: saved.ccso_edge_clf == Some(true),
            band_log2,
        };
        merge_into(
            &reused.rows,
            (plane, grid.cols, reused.triples.len()),
            variant,
            &mut merged,
        );
        let offsets: Vec<(u8, i32)> = saved
            .ccso_offset_idx
            .iter()
            .map(|&index| (index, ccso_offset(index, scale).unwrap_or(0)))
            .collect();
        if offsets.len() != variant.classes() {
            continue;
        }
        let bits = Bits::whole(1 + 2 + index_bits);
        for flags in core::iter::once(None).chain(source.on.as_deref().map(Some)) {
            let mut choice = evaluate(
                input,
                (plane, cdfs, grid.cols),
                &merged,
                (&reused.triples, variant),
                (Some((&offsets, bits)), flags),
            )?;
            choice.params.reuse_ccso = true;
            choice.params.sb_reuse_ccso = flags.is_some();
            choice.params.ccso_ref_idx = Some(ref_index);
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

/// The first `count` triples: [`LADDER`], then the other values of
/// `ccso_ext_filter` `0..=6` (its semantics forbid 7), `ccso_scale_idx` `0..=3` and
/// `ccso_quant_idx` `0..=3`, by ext filter, scale and quant.
fn ladder(count: usize) -> Vec<(u8, u8, u8)> {
    let rest = (0..7u8)
        .flat_map(|ext| {
            (0..4u8).flat_map(move |scale| (0..4u8).map(move |quant| (ext, scale, quant)))
        })
        .filter(|entry| !LADDER.contains(entry));
    LADDER.into_iter().chain(rest).take(count).collect()
}

/// Every variant of the ladder: band-offset-only classes of each candidate
/// with `ccso_ext_filter` and `ccso_quant_idx` `0` (one per scale), and the
/// band and edge classes of each candidate; then the band offsets of those
/// candidates with `ccso_max_band_log2` `4..=bo_band_log2`. When
/// `bo_all_scales` is true, also adds any missing `ccso_scale_idx` in `0..=3`
/// for band-only mode over candidate `0`'s band statistics.
#[inline(never)]
fn variants(
    ladder: &[(u8, u8, u8)],
    bo_band_log2: u8,
    fast: bool,
    bo_all_scales: bool,
) -> Vec<Variant> {
    let mut out = Vec::with_capacity(ladder.len() * 12);
    let mut push = |candidate, scale, bo_only, edge_clf, band_log2| {
        out.push(Variant {
            candidate,
            scale,
            bo_only,
            edge_clf,
            band_log2,
        });
    };
    let mut seen_bo_scales = 0u8;
    for (candidate, &(ext, scale, quant)) in ladder.iter().enumerate() {
        let edge = !fast && ccso_quant_step(scale, quant) != 0;
        let bo_only = !fast && (ext, quant) == (0, 0);
        if bo_only {
            seen_bo_scales |= 1u8 << scale;
        }
        for band_log2 in 0..4u8 {
            if bo_only {
                push(candidate, scale, true, false, band_log2);
            }
            push(candidate, scale, false, false, band_log2);
            if edge {
                push(candidate, scale, false, true, band_log2);
            }
        }
    }
    if !fast {
        for (candidate, &(ext, scale, quant)) in ladder.iter().enumerate() {
            if (ext, quant) == (0, 0) {
                for band_log2 in 4..=bo_band_log2 {
                    push(candidate, scale, true, false, band_log2);
                }
            }
        }
        if bo_all_scales && !ladder.is_empty() {
            for scale in 0..4u8 {
                if (seen_bo_scales & (1u8 << scale)) == 0 {
                    for band_log2 in 0..=bo_band_log2 {
                        push(0, scale, true, false, band_log2);
                    }
                }
            }
        }
    }
    out
}

/// Paired edge and wide band statistics for one row of CCSO units.
pub(super) type UnitRow = (Vec<CcsoStats>, Vec<CcsoStats<BO_CLASSES>>);

/// Read the selected statistics directly in raster order and fold their
/// classes into the coded set for this variant.
fn merge_into(
    rows: &[UnitRow],
    (plane, cols, candidates): (usize, usize, usize),
    variant: Variant,
    out: &mut Vec<(i64, u32)>,
) {
    fn merge<'a, const N: usize>(
        stats: impl Iterator<Item = &'a CcsoStats<N>>,
        variant: Variant,
        out: &mut [(i64, u32)],
    ) {
        const EDGES: usize = EDGE_CLASSES * EDGE_CLASSES;
        let bands = N / EDGES;
        let interval = variant.edge_interval();
        let edges: [usize; EDGES] = core::array::from_fn(|pair| {
            let a = (pair / EDGE_CLASSES).min(interval - 1);
            let b = (pair % EDGE_CLASSES).min(interval - 1);
            (a * interval + b) << variant.band_log2
        });
        let shift = bands.ilog2() - u32::from(variant.band_log2);
        for (unit, slot) in stats.zip(out.chunks_exact_mut(variant.classes())) {
            for (edge, &first) in edges.iter().enumerate() {
                let dst = &mut slot[first..first + (1 << variant.band_log2)];
                for band in 0..bands {
                    let target = &mut dst[band >> shift];
                    target.0 += unit.sum[edge * bands + band];
                    target.1 += unit.count[edge * bands + band];
                }
            }
        }
    }
    out.clear();
    out.resize(rows.len() * cols * variant.classes(), (0, 0));
    if variant.band_log2 > 3 {
        let start = plane * cols;
        merge(
            rows.iter()
                .flat_map(|(_, bands)| &bands[start..start + cols]),
            variant,
            out,
        );
    } else {
        let start = (plane * candidates + variant.candidate) * cols;
        merge(
            rows.iter().flat_map(|(row, _)| &row[start..start + cols]),
            variant,
            out,
        );
    }
}

/// The cost, parameters and unit flags of `variant` on `plane`, whose units
/// hold the coded-class sums `merged`: with `fixed`, its offsets and header
/// bits; with `flags`, the unit flags, which then cost no bits.
fn evaluate(
    input: &CcsoInput<'_>,
    (plane, cdfs, grid_cols): (usize, &[Vec<u16>], usize),
    merged: &[(i64, u32)],
    (ladder, variant): (&[(u8, u8, u8)], Variant),
    (fixed, flags): (FixedParams<'_>, Option<&[bool]>),
) -> Result<PlaneChoice> {
    #[cfg(test)]
    super::record_trial(input.trial_counts, |c| &c.ccso_variants);
    let (ext_filter, _, quant) = ladder[variant.candidate];
    let scale = variant.scale;
    let classes = variant.classes();
    let unit_count = merged.len() / classes;
    let mut on = flags.map_or_else(|| vec![true; unit_count], <[bool]>::to_vec);
    let mut result = None;
    for _ in 0..if flags.is_some() { 1 } else { 2 } {
        let mut totals = vec![(0i64, 0u32); classes];
        for unit in merged
            .chunks_exact(classes)
            .zip(&on)
            .filter_map(|(unit, &on)| on.then_some(unit))
        {
            for (total, &(sum, count)) in totals.iter_mut().zip(unit) {
                total.0 += sum;
                total.1 += count;
            }
        }
        let offsets: Vec<(u8, i32)> = if let Some((offsets, _)) = fixed {
            offsets.to_vec()
        } else {
            totals
                .iter()
                .map(|&(sum, count)| {
                    (0..OFFSET_INDICES)
                        .filter_map(|index| Some((index, ccso_offset(index, scale)?)))
                        .min_by_key(|&(index, offset)| {
                            rd(
                                offset_delta(sum, count, offset),
                                unary_cost(u32::from(index), 7),
                                input.lambda,
                            )
                        })
                        .unwrap_or((0, 0))
                })
                .collect()
        };
        let deltas: Vec<i64> = merged
            .chunks_exact(classes)
            .map(|unit| {
                unit.iter()
                    .zip(&offsets)
                    .map(|(&(sum, count), &(_, offset))| offset_delta(sum, count, offset))
                    .sum()
            })
            .collect();
        let (flags, flag_bits) = match flags {
            Some(flags) => (flags.to_vec(), Bits::default()),
            None => decide(input, (plane, cdfs, grid_cols), &deltas)?,
        };
        let header = fixed.map_or_else(
            || header_bits(input, variant, ladder, &offsets),
            |(_, bits)| bits,
        );
        let distortion = deltas
            .iter()
            .zip(&flags)
            .filter_map(|(&delta, &on)| on.then_some(delta))
            .sum();
        let cost = rd(distortion, header + flag_bits, input.lambda);
        let unchanged = flags == on || !flags.iter().any(|&f| f);
        on = flags;
        result = Some((cost, offsets));
        if unchanged {
            break;
        }
    }
    let (cost, offsets) = result.unwrap_or((i128::MAX, Vec::new()));
    let ccso_offset_idx = CcsoOffsets::from_iter_checked(offsets.iter().map(|&(index, _)| index))
        .ok_or(Error::Unsupported {
        what: "more CCSO offsets than a plane codes",
    })?;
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
fn header_bits(
    input: &CcsoInput<'_>,
    variant: Variant,
    ladder: &[(u8, u8, u8)],
    offsets: &[(u8, i32)],
) -> Bits {
    let (_, _, quant) = ladder[variant.candidate];
    let scale = variant.scale;
    let reuse = if input.core.frame_type == Some(FrameType::Inter) {
        2
    } else {
        0
    };
    let fields = if variant.bo_only {
        1 + 2 + 3
    } else {
        1 + 2 + 2 + 3 + u32::from(ccso_quant_step(scale, quant) != 0) + 2
    };
    Bits::whole(1 + reuse + fields)
        + offsets
            .iter()
            .map(|&(index, _)| unary_cost(u32::from(index), 7))
            .sum()
}

/// Turns each unit of `plane` on when its squared-error change `deltas`
/// pays for the `ccso_blk` rate of the CDF as it adapts in coding order.
/// Returns the flags in raster order and their bits.
fn decide(
    input: &CcsoInput<'_>,
    (plane, cdfs, grid_cols): (usize, &[Vec<u16>], usize),
    deltas: &[i64],
) -> Result<(Vec<bool>, Bits)> {
    let mut on = vec![false; deltas.len()];
    let mut bits = Bits::default();
    let mut rows: [Vec<u16>; BLK_CONTEXTS] = core::array::from_fn(|ctx| {
        cdfs.get(ctx)
            .map_or_else(Vec::new, |row| vec![0; row.len()])
    });
    for tile in 0..tile_count(input.core) {
        let mut map = CcsoBlockMap::new(input.seq, input.core, tile).map_err(coding("ccso map"))?;
        for (dst, src) in rows.iter_mut().zip(cdfs) {
            dst.copy_from_slice(src);
        }
        for unit in map.units() {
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
            let take = rd(delta, on_bits, input.lambda) < rd(0, off, input.lambda);
            adapt_cdf_u16(row, Symbol::new(u8::from(take))).map_err(coding("ccso_blk CDF"))?;
            map.set(plane, unit, take).map_err(coding("ccso map"))?;
            on[unit.0 * grid_cols + unit.1] = take;
            bits += if take { on_bits } else { off };
        }
    }
    Ok((on, bits))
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
    let variant = Variant {
        candidate: 0,
        scale: entry.1,
        bo_only: params.ccso_bo_only == Some(true),
        edge_clf: params.ccso_edge_clf == Some(true),
        band_log2: params.ccso_max_band_log2.unwrap_or(0),
    };
    let classes = variant.classes();
    let mut sums = vec![(0, 0); classes];
    let mut merged = Vec::new();
    for row in 0..grid.rows {
        let wide = variant.band_log2 > 3;
        let (frames, core) = (input.frames, input.core);
        let stats = frames.ccso_stats(core, (grid, row), (plane + 1, wide), &[entry])?;
        merge_into(&[stats], (plane, grid.cols, 1), variant, &mut merged);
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
    use crate::test_support::{assert_same_samples, avm_decode, avm_decoder, decode, recon_bytes};
    use splot_recon::{BitDepth, PixelFormat};

    #[test]
    fn bo_all_scales_emits_all_four_scales_without_duplicates() {
        for (count, bo_log2) in [(1, 3), (8, 3), (8, 6), (112, 6)] {
            let entries = ladder(count);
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
        let frame = SourceFrame::new(&config, 0, planes).unwrap();
        let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        let plan = crate::gop::plan(0, config.keyint);
        let coded = coder.encode_frame(&frame, &plan, 240).unwrap();
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(&coded.temporal_unit);
        let obu = |t| {
            parsed
                .obus
                .iter()
                .find(|o| o.header.obu_type == t)
                .unwrap()
                .payload
        };
        let zero = splot_core::span::ByteOffset::new(0);
        let mut seq_r = splot_core::bitio::BitReader::new(
            obu(splot_core::types::ObuType::SequenceHeader),
            zero,
        );
        let seq = splot_core::headers::sequence::parse_sequence_header(&mut seq_r).unwrap();
        let mut fh_r =
            splot_core::bitio::BitReader::new(obu(splot_core::types::ObuType::ClosedLoopKey), zero);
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
            .map_or_else(Vec::new, |c| c.planes.to_vec());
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
        let Some(avmdec) = avm_decoder() else {
            return;
        };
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
}
