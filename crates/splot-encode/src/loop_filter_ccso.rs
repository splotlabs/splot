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
    CcsoBlockMap, CcsoGrid, EncoderReferences, FrameStart, ccso_offset, ccso_taps, tile_count,
};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::{CcsoOffsets, CcsoPlaneParams, FrameType, ccso_quant_step};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::symbol::Symbol;
use splot_parallel::WorkerPool;
use splot_recon::{DecodedFrame, PlaneId};

use super::coding;
use crate::error::{Error, Result};
use crate::frame::SourceFrame;
use crate::intra_frame::map_tiles;

use crate::kernels::ccso::{BO_CLASSES, CcsoRow, CcsoStats, EDGE_CLASSES, accumulate_simd};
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
    pub(super) deblocked: &'a DecodedFrame<u16>,
    pub(super) filtered: &'a DecodedFrame<u16>,
    pub(super) source: &'a SourceFrame,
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
    bo_only: bool,
    edge_clf: bool,
    band_log2: u8,
    /// The base 2 logarithm of the band count of the statistics it merges:
    /// `3`, or `6` for the band-offset statistics.
    stats_log2: u8,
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

    /// The coded class of statistics class `class`.
    const fn class(self, class: usize) -> usize {
        let bands = 1 << self.stats_log2;
        let band = (class % bands) >> (self.stats_log2 - self.band_log2);
        let edges = class / bands;
        let (mut cls0, mut cls1) = (edges / EDGE_CLASSES, edges % EDGE_CLASSES);
        if self.bo_only {
            (cls0, cls1) = (0, 0);
        } else if self.edge_clf {
            (cls0, cls1) = (
                if cls0 > 1 { 1 } else { cls0 },
                if cls1 > 1 { 1 } else { cls1 },
            );
        }
        ((cls0 * self.edge_interval() + cls1) << self.band_log2) + band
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
/// offsets.
pub(super) fn search(
    input: &CcsoInput<'_>,
    candidates: usize,
    bo_band_log2: u8,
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
    let planes = if input.filtered.plane(PlaneId::U).is_some() {
        3
    } else {
        1
    };
    let wide = bo_band_log2 > 3;
    let rows = map_tiles(input.pool, (0..grid.rows).collect(), |row| {
        unit_row_stats(input, grid, row, (planes, wide), ladder)
    })?;
    let reused = reuse_sources(input, grid, planes)?;
    let mut params: [CcsoPlaneParams; 3] = Default::default();
    let mut blocks = Vec::new();
    let variant_list = variants(ladder, bo_band_log2, input.fast);
    for plane in 0..planes {
        let stats: Vec<Vec<CcsoStats>> = (0..ladder.len())
            .map(|candidate| {
                rows.iter()
                    .flat_map(|(row, _)| {
                        let start = (plane * ladder.len() + candidate) * grid.cols;
                        row[start..start + grid.cols].iter().cloned()
                    })
                    .collect()
            })
            .collect();
        let bands: Vec<CcsoStats<BO_CLASSES>> = rows
            .iter()
            .filter_map(|(_, bands)| bands.get(plane * grid.cols..(plane + 1) * grid.cols))
            .flatten()
            .cloned()
            .collect();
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
            if variant.stats_log2 == 6 {
                merge_into(&bands, variant, &mut merged_buf);
            } else {
                merge_into(&stats[variant.candidate], variant, &mut merged_buf);
            }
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
                if variant.stats_log2 == 6 {
                    merge_into(&bands, variant, &mut merged_buf);
                } else {
                    merge_into(&stats[variant.candidate], variant, &mut merged_buf);
                }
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
/// statistics of the reused triples (in [`unit_row_stats`] layout, one row
/// of tables per grid row) with their 64-band statistics.
struct Reused {
    sources: Vec<ReuseSource>,
    triples: Vec<(u8, u8, u8)>,
    rows: Vec<(Vec<CcsoStats>, Vec<CcsoStats<BO_CLASSES>>)>,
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
            if !saved.ccso_planes {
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
                .filter(|blocks| blocks.len() == grid.rows * grid.cols)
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
            unit_row_stats(input, grid, row, (planes, true), triples)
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
    for source in &reused.sources {
        let (ref_index, saved, triple) = (source.ref_index, source.saved, source.triple);
        if source.plane != plane {
            continue;
        }
        let band_log2 = saved.ccso_max_band_log2.unwrap_or(0);
        let variant = Variant {
            candidate: triple,
            bo_only: saved.ccso_bo_only == Some(true),
            edge_clf: saved.ccso_edge_clf == Some(true),
            band_log2,
            stats_log2: if band_log2 > 3 { 6 } else { 3 },
        };
        let stride = reused.triples.len();
        let mut merged = Vec::new();
        if variant.stats_log2 == 6 {
            let bands: Vec<CcsoStats<BO_CLASSES>> = reused
                .rows
                .iter()
                .filter_map(|(_, bands)| bands.get(plane * grid.cols..(plane + 1) * grid.cols))
                .flatten()
                .cloned()
                .collect();
            merge_into(&bands, variant, &mut merged);
        } else {
            let stats: Vec<CcsoStats> = reused
                .rows
                .iter()
                .flat_map(|(row, _)| {
                    let start = (plane * stride + triple) * grid.cols;
                    row[start..start + grid.cols].iter().cloned()
                })
                .collect();
            merge_into(&stats, variant, &mut merged);
        }
        let scale = saved.ccso_scale_idx.unwrap_or(0);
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
/// candidates with `ccso_max_band_log2` `4..=bo_band_log2`.
#[inline(never)]
fn variants(ladder: &[(u8, u8, u8)], bo_band_log2: u8, fast: bool) -> Vec<Variant> {
    let mut out = Vec::with_capacity(ladder.len() * 12);
    let mut push = |candidate, bo_only, edge_clf, band_log2, stats_log2| {
        out.push(Variant {
            candidate,
            bo_only,
            edge_clf,
            band_log2,
            stats_log2,
        });
    };
    for (candidate, &(ext, scale, quant)) in ladder.iter().enumerate() {
        let edge = !fast && ccso_quant_step(scale, quant) != 0;
        let bo_only = !fast && (ext, quant) == (0, 0);
        for band_log2 in 0..4u8 {
            if bo_only {
                push(candidate, true, false, band_log2, 3);
            }
            push(candidate, false, false, band_log2, 3);
            if edge {
                push(candidate, false, true, band_log2, 3);
            }
        }
    }
    if !fast {
        for (candidate, &(ext, _, quant)) in ladder.iter().enumerate() {
            if (ext, quant) == (0, 0) {
                for band_log2 in 4..=bo_band_log2 {
                    push(candidate, true, false, band_log2, 6);
                }
            }
        }
    }
    out
}

/// The coded-class sums and counts of `variant` in each unit of `stats`,
/// written flat (`stats.len() * variant.classes()`) into `out`.
fn merge_into<const N: usize>(stats: &[CcsoStats<N>], variant: Variant, out: &mut Vec<(i64, u32)>) {
    let classes = variant.classes();
    out.clear();
    out.resize(stats.len() * classes, (0, 0));
    for (unit, slot) in stats.iter().zip(out.chunks_exact_mut(classes)) {
        for class in 0..N {
            let target = &mut slot[variant.class(class)];
            target.0 += unit.sum[class];
            target.1 += unit.count[class];
        }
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
    let (ext_filter, scale, quant) = ladder[variant.candidate];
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
    let (_, scale, quant) = ladder[variant.candidate];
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

/// The statistics of unit row `row`, indexed
/// `(plane * ladder.len() + candidate) * grid.cols + unit column`, and with
/// `wide` the 64-band statistics of each plane at `plane * grid.cols + unit
/// column`.
fn unit_row_stats(
    input: &CcsoInput<'_>,
    grid: CcsoGrid,
    row: usize,
    (planes, wide): (usize, bool),
    ladder: &[(u8, u8, u8)],
) -> Result<(Vec<CcsoStats>, Vec<CcsoStats<BO_CLASSES>>)> {
    let missing = || Error::Unsupported {
        what: "a CCSO plane the frame does not have",
    };
    let luma = input.deblocked.plane(PlaneId::Y).ok_or_else(missing)?;
    let (luma_width, luma_height) = (luma.storage_size().width(), luma.storage_size().height());
    let luma_stride = luma.stride_samples();
    let format = input.filtered.info().pixel_format();
    let band_shift = u32::from(input.filtered.bit_depth().bits()) - 3;
    let taps: Vec<[(isize, isize); 2]> = ladder
        .iter()
        .map(|&(ext_filter, ..)| ccso_taps(ext_filter))
        .collect::<core::result::Result<_, _>>()
        .map_err(coding("ccso taps"))?;
    let mut stats = vec![CcsoStats::default(); planes * ladder.len() * grid.cols];
    let mut bands = vec![CcsoStats::default(); if wide { planes * grid.cols } else { 0 }];
    let tiles = tile_starts(input);
    let x_clamps: Vec<(isize, isize)> = (0..grid.cols)
        .map(|col| luma_clamp(tiles.1, col << grid.luma_size_log2, luma_width))
        .collect();
    let mut unique_taps: Vec<[(isize, isize); 2]> = Vec::new();
    let tap_indices: Vec<usize> = taps
        .iter()
        .map(|pair| {
            unique_taps
                .iter()
                .position(|existing| existing == pair)
                .unwrap_or_else(|| {
                    let idx = unique_taps.len();
                    unique_taps.push(*pair);
                    idx
                })
        })
        .collect();
    let mut center_buf = Vec::new();
    let mut tap_bufs: Vec<[Vec<u16>; 2]> = vec![[Vec::new(), Vec::new()]; unique_taps.len()];
    let luma_samples = luma.samples();
    let gather_row = |dst: &mut Vec<u16>,
                      y_luma: isize,
                      (min_y, max_y): (isize, isize),
                      (dx, dy): (isize, isize),
                      (width, sub_x): (usize, usize),
                      unit_x: &dyn Fn(usize) -> usize| {
        let ly = (y_luma + dy).clamp(min_y, max_y) as usize;
        dst.clear();
        let Some(luma_row) = luma_samples.get(ly * luma_stride..ly * luma_stride + luma_width)
        else {
            dst.resize(width, 0);
            return;
        };
        if sub_x == 0 && dx == 0 {
            dst.extend_from_slice(&luma_row[..width]);
            return;
        }
        for (col, &(min_x, max_x)) in x_clamps.iter().enumerate() {
            let x0 = unit_x(col);
            let x1 = unit_x(col + 1);
            if x0 >= x1 {
                continue;
            }
            if sub_x == 0 {
                let first_in = (min_x - dx).max(x0 as isize) as usize;
                let last_ex = (max_x + 1 - dx).min(x1 as isize).max(first_in as isize) as usize;
                let left_fill = first_in.min(x1) - x0;
                if left_fill > 0 {
                    dst.resize(dst.len() + left_fill, luma_row[min_x as usize]);
                }
                if last_ex > first_in {
                    let src_start = (first_in as isize + dx) as usize;
                    let len = last_ex - first_in;
                    dst.extend_from_slice(&luma_row[src_start..src_start + len]);
                }
                let right_fill = x1 - last_ex.min(x1);
                if right_fill > 0 {
                    dst.resize(dst.len() + right_fill, luma_row[max_x as usize]);
                }
            } else {
                for x in x0..x1 {
                    let lx = (((x << sub_x) as isize) + dx).clamp(min_x, max_x) as usize;
                    dst.push(luma_row[lx]);
                }
            }
        }
    };
    for (plane, id) in [PlaneId::Y, PlaneId::U, PlaneId::V]
        .into_iter()
        .enumerate()
        .take(planes)
    {
        let (sub_x, sub_y) = if plane == 0 {
            (0, 0)
        } else {
            (
                usize::from(format.subsampling_x()),
                usize::from(format.subsampling_y()),
            )
        };
        let size = input.source.plane_sizes()[plane];
        let source = &input.source.planes()[plane];
        let filtered = input.filtered.plane(id).ok_or_else(missing)?;
        let unit_x = |col: usize| ((col << grid.luma_size_log2) >> sub_x).min(size.width());
        let top = (row << grid.luma_size_log2) >> sub_y;
        let bottom = (((row + 1) << grid.luma_size_log2) >> sub_y).min(size.height());
        let (min_y, max_y) = luma_clamp(tiles.0, row << grid.luma_size_log2, luma_height);
        for y in top..bottom {
            let y_luma = (y << sub_y) as isize;
            gather_row(
                &mut center_buf,
                y_luma,
                (min_y, max_y),
                (0, 0),
                (size.width(), sub_x),
                &unit_x,
            );
            for (pair, bufs) in unique_taps.iter().zip(&mut tap_bufs) {
                gather_row(
                    &mut bufs[0],
                    y_luma,
                    (min_y, max_y),
                    pair[0],
                    (size.width(), sub_x),
                    &unit_x,
                );
                gather_row(
                    &mut bufs[1],
                    y_luma,
                    (min_y, max_y),
                    pair[1],
                    (size.width(), sub_x),
                    &unit_x,
                );
            }
            let stride = filtered.stride_samples();
            let (Some(source_row), Some(filtered_row)) = (
                source.get(y * size.width()..(y + 1) * size.width()),
                filtered
                    .samples()
                    .get(y * stride..y * stride + size.width()),
            ) else {
                return Err(missing());
            };
            for (candidate, (&(_, scale, quant), &tap_idx)) in
                ladder.iter().zip(&tap_indices).enumerate()
            {
                let [tap0_buf, tap1_buf] = &tap_bufs[tap_idx];
                let quant_step = ccso_quant_step(scale, quant);
                let base = (plane * ladder.len() + candidate) * grid.cols;
                for col in 0..grid.cols {
                    let span = unit_x(col)..unit_x(col + 1);
                    let samples = CcsoRow {
                        center: &center_buf[span.clone()],
                        tap0: &tap0_buf[span.clone()],
                        tap1: &tap1_buf[span.clone()],
                        source: &source_row[span.clone()],
                        filtered: &filtered_row[span],
                    };
                    accumulate_simd(samples, quant_step, band_shift, &mut stats[base + col]);
                    if wide && candidate == 0 {
                        let shift = band_shift - 3;
                        accumulate_simd(
                            samples,
                            quant_step,
                            shift,
                            &mut bands[plane * grid.cols + col],
                        );
                    }
                }
            }
        }
    }
    Ok((stats, bands))
}

/// The `MiRowStarts` and `MiColStarts` of the frame when its filters stay
/// inside their tile, `None` when they read the whole picture.
fn tile_starts<'a>(input: &CcsoInput<'a>) -> (Option<&'a [u32]>, Option<&'a [u32]>) {
    let across = input
        .seq
        .filter
        .is_some_and(|filter| filter.disable_loopfilters_across_tiles);
    match input.core.tile_info.as_ref().filter(|_| across) {
        Some(info) => (Some(&info.mi_row_starts[..]), Some(&info.mi_col_starts[..])),
        None => (None, None),
    }
}

/// The § 7.19.1 luma clamp range of the unit that starts at luma sample
/// `start` on a picture axis of `len` samples: its tile with `starts`, else
/// the picture.
fn luma_clamp(starts: Option<&[u32]>, start: usize, len: usize) -> (isize, isize) {
    let frame_max = len as isize - 1;
    let Some(starts) = starts else {
        return (0, frame_max);
    };
    let mi = start / 4;
    starts
        .windows(2)
        .find(|pair| (pair[0] as usize..pair[1] as usize).contains(&mi))
        .map_or((0, frame_max), |pair| {
            let min = (pair[0] as isize * 4).min(frame_max);
            (min, (pair[1] as isize * 4 - 1).min(frame_max).max(min))
        })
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
        bo_only: params.ccso_bo_only == Some(true),
        edge_clf: params.ccso_edge_clf == Some(true),
        band_log2: params.ccso_max_band_log2.unwrap_or(0),
        stats_log2: 3,
    };
    let mut sums = vec![(0, 0); variant.classes()];
    for row in 0..grid.rows {
        let (stats, _) = unit_row_stats(input, grid, row, (plane + 1, false), &[entry])?;
        for unit in &stats[plane * grid.cols..] {
            for class in 0..crate::kernels::ccso::CLASSES {
                let target = &mut sums[variant.class(class)];
                target.0 += unit.sum[class];
                target.1 += unit.count[class];
            }
        }
    }
    Ok(sums)
}
