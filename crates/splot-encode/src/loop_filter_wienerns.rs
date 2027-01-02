// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma loop restoration by rate and distortion: the frame Wiener-NS filter
//! (§ 5.20.10.6, § 7.20.3) and the type of each unit (§ 5.20.10.5).
//!
//! One pass over the CDEF and CCSO output keeps the normal equations of each
//! unit (one worker-pool job per unit). The filter is their least-squares
//! solution, rounded to the coded precision and clipped to the coded range,
//! for the coefficient subset that minimizes the predicted squared error plus
//! the bank bits. A later pass refits on the units that take the filter. The
//! decoder filters the frame with each candidate; each unit then takes `none`,
//! PC-Wiener or Wiener-NS with the exact rate of the adapting CDFs, and the
//! frame takes the plane type and bank of the lowest total cost. An inter
//! frame also tries the bank of its primary reference (`temporal_pred_flag`).

use std::collections::BTreeMap;

use crate::encoder_syntax::{
    LrLayout, LrSampleMask, LrSourceBlock, LrSymbol, LrUnit, LrUnitType, ReconFrame,
    pc_wiener_filter_set_index, pc_wiener_subclass_table,
};
use crate::headers::{FrameFilterParams, FrameWienerNs};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::DECODE_NUM_FILTER_CLASSES;
use splot_core::headers::frame::{
    FrameHeaderCore, FrameRestorationType, FrameType, RESTRICTED_ORDER_HINT,
    WienerNsFrameFilterBank,
};
use splot_core::headers::sequence::{SequenceHeader, SuperblockSize};
use splot_core::symbol::Symbol;
use splot_core::tile::InlineVec;
use splot_parallel::WorkerPool;
use splot_recon::{DecodedFrameInfo, PC_WIENER_LUT_CLASSES};

use super::ccso::rd;
use super::samples::{FilterFrames, Region, RestoredPart, Stage};
use super::weights::{UNIT_WEIGHT_Q8, scale_i64_q8};
use super::{Search, coding};
use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;
use crate::kernels::wiener::{CELL, LumaAccumulator, WienerStats};
use crate::preset::{FrameKind, PresetParams};
use crate::rd::{Bits, Lambda, symbol_cost};
use crate::tile_writer::filters::lr_unit_symbols;

/// `WIENER_NS_PREC_BITS`.
const PREC: f64 = 128.0;
/// Coefficients of a luma and of a chroma filter.
const LUMA_COEFFS: usize = 16;
const CHROMA_COEFFS: usize = 18;
/// Chroma coefficients that weigh chroma taps (`WIENER_NS_SHORT_COEFFS`).
const CHROMA_SHORT: usize = 6;

#[cfg(test)]
thread_local! {
    /// Test hook: the chroma search keeps the largest unit size whose U or V
    /// plane still restores, whatever its cost.
    pub(super) static FORCE_LARGE_CHROMA: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether [`FORCE_LARGE_CHROMA`] is set on this thread.
fn force_large_chroma() -> bool {
    #[cfg(test)]
    {
        FORCE_LARGE_CHROMA.with(core::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// One frame-level choice: its cost and distortion change relative to
/// restoration off, its filter parameters and the type of each restoring unit.
#[derive(Clone)]
pub(super) struct Choice {
    pub(super) cost: i128,
    pub(super) distortion: i64,
    weighted_distortion: i64,
    pub(super) params: FrameFilterParams,
    pub(super) lr_on: BTreeMap<LrUnit, LrUnitType>,
}

impl Choice {
    /// A zero-cost frame choice with every loop restoration plane disabled.
    pub(super) const fn off(params: &FrameFilterParams) -> Self {
        Self {
            cost: 0,
            distortion: 0,
            weighted_distortion: 0,
            params: FrameFilterParams {
                lr_luma_unit_size: None,
                lr_luma_wiener_ns: None,
                lr_chroma_unit_size: None,
                lr_chroma_wiener_ns: [None; 2],
                ..*params
            },
            lr_on: BTreeMap::new(),
        }
    }
}

/// Running state across luma restoration bank candidates.
struct LumaBest {
    best: Choice,
    best_options: Options,
    best_non_off: Option<(Choice, Options)>,
    cdf_cache: LrCdfCache,
}

impl LumaBest {
    fn consider(&mut self, choice: Choice, options: Options) -> (bool, bool) {
        let non_off_better = !choice.lr_on.is_empty()
            && self
                .best_non_off
                .as_ref()
                .is_none_or(|(b, _)| choice.cost < b.cost);
        if non_off_better {
            self.best_non_off = Some((choice.clone(), options.clone()));
        }
        let better = choice.cost < self.best.cost;
        if better {
            (self.best, self.best_options) = (choice, options);
        }
        (better, non_off_better)
    }
}

/// A restoration unit and the layout of its tile.
type CodedUnit = (usize, LrUnit);

/// The restoration units of a frame in coding order and the blocks each filters.
struct Units {
    coded: Vec<CodedUnit>,
    /// The [`LrSourceBlock`]s of each unit in `coded`.
    blocks: Vec<Vec<LrSourceBlock>>,
}

impl Units {
    /// The units every plane of the frame `core` codes in a frame `info`.
    fn new(seq: &SequenceHeader, core: &FrameHeaderCore, info: DecodedFrameInfo) -> Result<Self> {
        let (layouts, coded) = coded_units(seq, core)?;
        let blocks = coded.iter().map(|&(index, unit)| {
            let blocks = layouts[index].unit_sources(unit, info);
            blocks.map_err(coding("restoration unit"))
        });
        let blocks = blocks.collect::<Result<_>>()?;
        Ok(Self { coded, blocks })
    }

    /// The units of `plane` with all of them restoring with `kind`.
    fn all(&self, plane: usize, kind: LrUnitType) -> Vec<(LrUnit, LrUnitType)> {
        self.coded
            .iter()
            .filter(|(_, unit)| unit.plane == plane)
            .map(|&(_, unit)| (unit, kind))
            .collect()
    }

    /// The squared error of each unit in `coded`, and `0` past `plane` when
    /// given, from the regions of the units that `measure` sums.
    fn sse(
        &self,
        plane: Option<usize>,
        measure: impl FnOnce(&[Region]) -> Result<Vec<u64>>,
    ) -> Result<Vec<u64>> {
        let units = || self.coded.iter().map(|&(_, unit)| unit).zip(&self.blocks);
        let measured = |unit: LrUnit| plane.is_none_or(|plane| unit.plane == plane);
        let regions: Vec<Region> = units()
            .filter(|&(unit, _)| measured(unit))
            .flat_map(|(unit, blocks)| blocks.iter().map(move |block| (unit, block.rect)))
            .map(|(unit, r)| (unit.plane, (r.x(), r.y(), r.width(), r.height())))
            .collect();
        let mut sse = measure(&regions)?.into_iter();
        Ok(units()
            .map(|(unit, blocks)| {
                let count = if measured(unit) { blocks.len() } else { 0 };
                sse.by_ref().take(count).sum()
            })
            .collect())
    }

    /// The indices into `coded` of the units of `plane`.
    fn of_plane(&self, plane: usize) -> Vec<usize> {
        (0..self.coded.len())
            .filter(|&index| self.coded[index].1.plane == plane)
            .collect()
    }
}

/// The tile layouts of the frame `core`, and the units that every plane of it codes, in
/// coding order.
fn coded_units(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
) -> Result<(Vec<LrLayout>, Vec<CodedUnit>)> {
    let layouts = LrLayout::tiles(seq, core).map_err(coding("restoration layout"))?;
    let mut coded = Vec::new();
    for (index, layout) in layouts.iter().enumerate() {
        let units = layout.all_units().map_err(coding("restoration layout"))?;
        coded.extend(units.into_iter().map(|unit| (index, unit)));
    }
    Ok((layouts, coded))
}

/// The type candidates of each unit, in [`Units`] order, with their squared
/// error change from restoration off.
type Options = Vec<Vec<(Option<LrUnitType>, i64)>>;

/// The options for `n_units` luma units given each allowed `(kind, deltas)` pair.
fn luma_options(n_units: usize, kinds: &[(LrUnitType, &[i64])]) -> Options {
    (0..n_units)
        .map(|index| {
            core::iter::once((None, 0))
                .chain(
                    kinds
                        .iter()
                        .map(|&(kind, delta)| (Some(kind), delta[index])),
                )
                .collect()
        })
        .collect()
}

/// The options of the units `coded` of a chroma search: those of a chroma plane with
/// `deltas` turn on for them, in the order of its units, and the others keep their
/// type in `lr_on`.
fn chroma_options(
    coded: &[CodedUnit],
    lr_on: &BTreeMap<LrUnit, LrUnitType>,
    deltas: [&[i64]; 2],
) -> Options {
    let mut deltas = deltas.map(|deltas| deltas.iter());
    coded
        .iter()
        .map(|(_, unit)| {
            let delta = match unit.plane {
                0 => None,
                plane => deltas[plane - 1].next(),
            };
            delta.map_or_else(
                || vec![(lr_on.get(unit).copied(), 0)],
                |&delta| vec![(None, 0), (Some(LrUnitType::WienerNs), delta)],
            )
        })
        .collect()
}

fn for_each_parent_unit(
    coded: &[CodedUnit],
    large: &[CodedUnit],
    ratio: impl Fn(usize) -> usize,
    mut f: impl FnMut(usize, usize),
) {
    let mut last = [(0, 0); 3];
    for (_, unit) in large {
        let last = &mut last[unit.plane];
        *last = (last.0.max(unit.row), last.1.max(unit.col));
    }
    let cols = last.iter().map(|last| last.1 + 1).max().unwrap_or(0);
    let rows = last.iter().map(|last| last.0 + 1).max().unwrap_or(0);
    let place = |plane: usize, row: usize, col: usize| (plane * rows + row) * cols + col;
    let mut at = vec![0; 3 * rows * cols];
    for (index, (_, unit)) in large.iter().enumerate() {
        at[place(unit.plane, unit.row, unit.col)] = index;
    }
    for (child, (_, unit)) in coded.iter().enumerate() {
        let (ratio, last) = (ratio(unit.plane), last[unit.plane]);
        let (row, col) = (
            (unit.row / ratio).min(last.0),
            (unit.col / ratio).min(last.1),
        );
        f(child, at[place(unit.plane, row, col)]);
    }
}

/// The options of the units `large` of the same planes with units `ratio(plane)` times
/// as large: the sums of those of the `coded` units that each covers. The last unit of a
/// row or a column takes a rest below half a unit (§ 5.20.10.4), so no unit of `coded` is
/// in two of `large`.
fn merged_options(
    (coded, options): (&[CodedUnit], &Options),
    large: &[CodedUnit],
    ratio: impl Fn(usize) -> usize,
) -> Options {
    let mut merged = vec![Vec::new(); large.len()];
    for_each_parent_unit(coded, large, ratio, |child, parent_idx| {
        let parent = &mut merged[parent_idx];
        if parent.is_empty() {
            parent.clone_from(&options[child]);
        } else {
            for (sum, option) in parent.iter_mut().zip(&options[child]) {
                sum.1 += option.1;
            }
        }
    });
    merged
}

/// A frame with every unit of a plane restored with one type, and both of these.
pub(super) type Restored = ((usize, LrUnitType), ReconFrame);

/// The frames whose restoration the normal equations of the units fit, and the
/// worker pool.
type StatsInput<'a> = (&'a FilterFrames<'a>, Option<&'a WorkerPool>);

fn weight_distortion(delta: i64, plane_lambda: Lambda, outer: Lambda) -> i64 {
    if plane_lambda == outer {
        return delta;
    }
    let (own, out) = (
        i128::from(plane_lambda.sse_per_bit_q16().max(1)),
        i128::from(outer.sse_per_bit_q16()),
    );
    i64::try_from((i128::from(delta) * out) / own).unwrap_or(if delta < 0 {
        i64::MIN
    } else {
        i64::MAX
    })
}

fn bank_taps_eq(a: &WienerNsFrameFilterBank, b: &WienerNsFrameFilterBank) -> bool {
    a.classes.len() == b.classes.len()
        && a.classes
            .iter()
            .zip(&b.classes)
            .all(|(x, y)| x.coeffs == y.coeffs)
}

impl Search<'_> {
    #[inline(never)]
    fn plane_unit_weights(&self, units: &Units, plane: usize) -> Option<Vec<u32>> {
        if !self.frames.has_weights() {
            return None;
        }
        let fmt = self.info.pixel_format();
        let (sx, sy) = if plane == 0 {
            (0u8, 0u8)
        } else {
            (fmt.subsampling_x(), fmt.subsampling_y())
        };
        Some(
            units
                .of_plane(plane)
                .into_iter()
                .map(|index| {
                    let (mut sum, mut area) = (0u64, 0u64);
                    for block in &units.blocks[index] {
                        let r = block.rect;
                        let rect = (r.x() << sx, r.y() << sy, r.width() << sx, r.height() << sy);
                        let px = (rect.2 * rect.3) as u64;
                        sum += u64::from(self.frames.rect_weight_q8(rect)) * px;
                        area += px;
                    }
                    (sum + (area >> 1))
                        .checked_div(area)
                        .map_or(UNIT_WEIGHT_Q8, |v| v as u32)
                })
                .collect(),
        )
    }

    fn chroma_lambda(&self, preset: &PresetParams) -> Lambda {
        let format = self.info.pixel_format();
        self.lambda.for_chroma(
            preset.chroma_lambda_pct,
            format.subsampling_x(),
            format.subsampling_y(),
        )
    }

    fn min_luma_unit(&self) -> u32 {
        match self
            .seq
            .frame_sb_size(self.first_pass.frame_is_intra == Some(true))
        {
            SuperblockSize::Block64x64 => 64,
            SuperblockSize::Block128x128 => 128,
            SuperblockSize::Block256x256 => 256,
        }
    }

    fn min_chroma_unit(&self, luma_unit: u32) -> u32 {
        let format = self.info.pixel_format();
        let shift = format.subsampling_x().max(format.subsampling_y());
        let sb_min = self.min_luma_unit() >> shift;
        (luma_unit >> shift)
            .max(sb_min)
            .max(64 >> format.subsampling_y())
    }

    /// Whether `fast_filter_search` 1 fits no Wiener-NS filter to this inter
    /// frame: at most half of its 64x64 units have a coded block.
    fn few_coded_units(&self) -> bool {
        let units = self.recorder.single_set_cdef_indices(false);
        self.fast_level == 1
            && self.kind != FrameKind::Key
            && units.iter().flatten().count() * 2 <= units.len()
    }

    /// Rate-priced `PC-Wiener` luma loop restoration (including wider legal
    /// unit sizes up to `preset.lr_unit_sizes`).
    #[inline(never)]
    pub(super) fn restoration_pc_wiener_rd(
        &self,
        pc: &FrameFilterParams,
        preset: &PresetParams,
        restored: &mut Vec<Restored>,
    ) -> Result<Choice> {
        self.restoration_luma_core(pc, preset, restored, false)
    }

    /// Luma loop restoration of `pc` (PC-Wiener, Wiener-NS or Switchable at
    /// `pc`'s luma unit size or a larger one of `preset.lr_unit_sizes`),
    /// whichever costs least over the precomputed CDEF/CCSO output; restoration
    /// off returns no units.
    #[inline(never)]
    pub(super) fn restoration_luma_rd(
        &self,
        pc: &FrameFilterParams,
        preset: &PresetParams,
        restored: &mut Vec<Restored>,
    ) -> Result<Choice> {
        self.restoration_luma_core(pc, preset, restored, true)
    }

    fn restoration_luma_core(
        &self,
        pc: &FrameFilterParams,
        preset: &PresetParams,
        restored: &mut Vec<Restored>,
        allow_wns: bool,
    ) -> Result<Choice> {
        let filter = self.seq.filter;
        let pc_off = filter.lr_pc_wiener_disabled;
        let wns_off = !allow_wns || filter.lr_wiener_nonsep_disabled;
        let clamped_luma = pc
            .lr_luma_unit_size
            .map(|size| size.max(self.min_luma_unit()).min(512))
            .filter(|&size| units_fit_tiles(self.first_pass, size));
        let luma_off = FrameFilterParams {
            lr_luma_unit_size: None,
            ..*pc
        };
        let pc_clamped = FrameFilterParams {
            lr_luma_unit_size: clamped_luma,
            ..*pc
        };
        let pc = if (pc_off && wns_off) || clamped_luma.is_none() {
            return Ok(Choice {
                cost: 0,
                distortion: 0,
                weighted_distortion: 0,
                params: luma_off,
                lr_on: BTreeMap::new(),
            });
        } else {
            &pc_clamped
        };
        let core = self.header(pc)?;
        let units = Units::new(self.seq, &core, self.info)?;
        let mask = self
            .recorder
            .lr_sample_mask(self.seq, self.first_pass)
            .map_err(coding("LR sample mask"))?;
        let input = (&self.frames, self.pool);
        let off_bits = self.header(&luma_off)?.consumed_bits;
        let off_sse = units.sse(None, |regions| {
            Ok(self.frames.weighted_sse(Stage::Filtered, regions))
        })?;
        let pc_delta = if pc_off {
            Vec::new()
        } else {
            let (sse, frame) = self.restore(&core, &units, (0, LrUnitType::PcWiener))?;
            restored.push(((0, LrUnitType::PcWiener), frame));
            sse.iter()
                .zip(&off_sse)
                .map(|(&a, &b)| a as i64 - b as i64)
                .collect()
        };
        let mut state = LumaBest {
            best: Choice {
                cost: 0,
                distortion: 0,
                weighted_distortion: 0,
                params: luma_off,
                lr_on: BTreeMap::new(),
            },
            best_options: Options::new(),
            best_non_off: None,
            cdf_cache: LrCdfCache::default(),
        };
        let mut best_pc_non_off: Option<(Choice, Options)> = None;
        if !pc_off {
            let options = luma_options(units.coded.len(), &[(LrUnitType::PcWiener, &pc_delta)]);
            let trial = self.decide(
                (&core, pc),
                &units.coded,
                &options,
                (off_bits, 0),
                self.lambda,
                &mut state.cdf_cache,
            )?;
            if !trial.lr_on.is_empty() {
                best_pc_non_off = Some((trial.clone(), options.clone()));
            }
            state.consider(trial, options);
        }
        let temporal = if wns_off {
            InlineVec::empty(0)
        } else {
            self.temporal_banks(&core, 0, preset.wiener_ns_all_refs)
        };
        let mut luma_stats_cache: Option<(Vec<WienerStats>, UnitClassStats)> = None;
        if !wns_off {
            if self.fast_level >= 2 || self.few_coded_units() {
                for &index in &*temporal {
                    self.try_luma_bank(
                        &mut state,
                        restored,
                        (pc, &units, &off_sse, &pc_delta),
                        (off_bits, pc_off, true),
                        (Some(index), empty_bank()),
                    )?;
                }
            } else {
                #[cfg(test)]
                super::record_trial(self.trial_counts.as_ref(), |c| &c.wiener_fits);
                let counts: Vec<u8> = DECODE_NUM_FILTER_CLASSES
                    .iter()
                    .copied()
                    .filter(|&count| count > 1 && count <= preset.wiener_ns_classes)
                    .collect();
                let need_classes = (!counts.is_empty() && preset.wiener_ns > 0)
                    || self.has_multiclass_temporal(&core, &temporal);
                let map = if need_classes {
                    Some(self.frames.pc_wiener_classes(&core)?)
                } else {
                    None
                };
                let luma_weights = self.plane_unit_weights(&units, 0);
                let luma_weights_ref = luma_weights.as_deref();
                let (stats, mut classes, unit_classes) = match &map {
                    Some(map) => {
                        let (singles, _, unit_cls) = luma_class_stats_cached(
                            input,
                            mask.as_ref(),
                            &units,
                            &|x, y| map.class(x, y),
                            true,
                        )?;
                        let all_on = vec![true; singles.len()];
                        let weighted_cls =
                            sum_unit_classes_weighted(&unit_cls, &all_on, luma_weights_ref);
                        (singles, weighted_cls, unit_cls)
                    }
                    None => (
                        luma_stats_masked(input, mask.as_ref(), &units)?,
                        Vec::new(),
                        Vec::new(),
                    ),
                };
                let scored_temporal = self.rank_temporal_banks(
                    &core,
                    (0, &temporal),
                    (&stats, &unit_classes),
                    luma_weights_ref,
                    preset.wiener_ns_all_refs,
                    self.lambda,
                )?;
                for &index in &*scored_temporal {
                    self.try_luma_bank(
                        &mut state,
                        restored,
                        (pc, &units, &off_sse, &pc_delta),
                        (off_bits, pc_off, true),
                        (Some(index), empty_bank()),
                    )?;
                }
                let mut taken = vec![true; stats.len()];
                for pass in 0..preset.wiener_ns {
                    if pass > 0 && !unit_classes.is_empty() {
                        classes =
                            sum_unit_classes_weighted(&unit_classes, &taken, luma_weights_ref);
                    }
                    let shortlist = self.fit_luma_shortlist(
                        (&stats, &classes, &unit_classes),
                        &taken,
                        luma_weights_ref,
                        &counts,
                        preset,
                    )?;
                    if shortlist.is_empty() {
                        break;
                    }
                    let mut next_taken = Vec::new();
                    for (_, bank) in shortlist {
                        let t = self.try_luma_bank(
                            &mut state,
                            restored,
                            (pc, &units, &off_sse, &pc_delta),
                            (off_bits, pc_off, true),
                            (None, bank),
                        )?;
                        if next_taken.is_empty() {
                            next_taken = t;
                        }
                    }
                    if next_taken == taken || !next_taken.contains(&true) {
                        break;
                    }
                    taken = next_taken;
                }
                luma_stats_cache = Some((stats, unit_classes));
            }
        }
        let widened_from_off = state.best.lr_on.is_empty();
        if !state.best.lr_on.is_empty() {
            state.best = self.widen(
                state.best,
                (&units.coded, &state.best_options),
                (0, preset.lr_unit_sizes),
                (off_bits, 0),
                self.lambda,
                &mut state.cdf_cache,
            )?;
        } else if let Some((seed, seed_opts)) = state.best_non_off.take() {
            state.best = self.widen_from_seed(
                state.best,
                (seed, &units.coded, &seed_opts),
                (0, preset.lr_unit_sizes),
                (off_bits, 0),
                self.lambda,
                &mut state.cdf_cache,
            )?;
            if let Some((pc_seed, pc_opts)) = best_pc_non_off {
                state.best = self.widen_from_seed(
                    state.best,
                    (pc_seed, &units.coded, &pc_opts),
                    (0, preset.lr_unit_sizes),
                    (off_bits, 0),
                    self.lambda,
                    &mut state.cdf_cache,
                )?;
            }
        }
        if !wns_off
            && self.fast_level == 0
            && preset.wiener_ns > 0
            && let (Some(small_sz), Some(large_sz)) =
                (pc.lr_luma_unit_size, state.best.params.lr_luma_unit_size)
            && large_sz > small_sz
            && (widened_from_off || state.best.params.lr_luma_wiener_ns.is_some())
            && let Some((sb_stats, sb_unit_classes)) = luma_stats_cache.as_ref()
        {
            let ratio = (large_sz / small_sz).max(1) as usize;
            let lr_luma_wiener_ns = if pc_off {
                Some(match pc.lr_luma_wiener_ns {
                    Some(probe) => probe,
                    None => luma_probe()?,
                })
            } else {
                None
            };
            let widened_pc = FrameFilterParams {
                lr_luma_unit_size: Some(large_sz),
                lr_luma_wiener_ns,
                ..*pc
            };
            let w_core = self.header(&widened_pc)?;
            let w_units = Units::new(self.seq, &w_core, self.info)?;
            let w_weights = self.plane_unit_weights(&w_units, 0);
            let w_weights_ref = w_weights.as_deref();
            let (w_stats, w_classes, w_unit_classes) = if sb_unit_classes.is_empty() {
                (
                    merge_unit_stats(&units.coded, sb_stats, &w_units.coded, ratio),
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                let (singles, _, merged_cls) = merge_unit_class_stats(
                    &units.coded,
                    sb_stats,
                    sb_unit_classes,
                    &w_units.coded,
                    ratio,
                );
                let all_on = vec![true; singles.len()];
                let weighted_cls = sum_unit_classes_weighted(&merged_cls, &all_on, w_weights_ref);
                (singles, weighted_cls, merged_cls)
            };
            let counts: Vec<u8> = DECODE_NUM_FILTER_CLASSES
                .iter()
                .copied()
                .filter(|&count| count > 1 && count <= preset.wiener_ns_classes)
                .collect();
            let w_taken = vec![true; w_stats.len()];
            let shortlist = self.fit_luma_shortlist(
                (&w_stats, &w_classes, &w_unit_classes),
                &w_taken,
                w_weights_ref,
                &counts,
                preset,
            )?;
            if !shortlist.is_empty() {
                let mut w_off = vec![0u64; w_units.coded.len()];
                let mut w_pc_delta = vec![0i64; if pc_off { 0 } else { w_units.coded.len() }];
                for_each_parent_unit(
                    &units.coded,
                    &w_units.coded,
                    |of| if of == 0 { ratio } else { 1 },
                    |child, parent| {
                        w_off[parent] += off_sse[child];
                        if !pc_off {
                            w_pc_delta[parent] += pc_delta[child];
                        }
                    },
                );
                let allow_sw = !pc_off && state.best.params.lr_luma_wiener_ns.is_some();
                for (_, bank) in shortlist {
                    self.try_luma_bank(
                        &mut state,
                        restored,
                        (&widened_pc, &w_units, &w_off, &w_pc_delta),
                        (off_bits, pc_off, allow_sw),
                        (None, bank),
                    )?;
                }
            }
        }
        Ok(state.best)
    }

    fn try_luma_bank(
        &self,
        state: &mut LumaBest,
        restored: &mut Vec<Restored>,
        (base_p, u, off, pcd): (&FrameFilterParams, &Units, &[u64], &[i64]),
        (off_bits, pc_off, allow_sw): (u64, bool, bool),
        (rst_ref_pic_idx, bank): (Option<u8>, WienerNsFrameFilterBank),
    ) -> Result<Vec<bool>> {
        let mut wns: Option<(Vec<i64>, ReconFrame)> = None;
        let (mut taken, mut better, mut non_off_better) = (None, false, false);
        let multi_luma = u
            .coded
            .iter()
            .filter(|(_, un)| un.plane == 0)
            .nth(1)
            .is_some();
        for switchable in [true, false] {
            if switchable && (pc_off || !allow_sw || !multi_luma) {
                continue;
            }
            let params = FrameFilterParams {
                lr_luma_wiener_ns: Some(FrameWienerNs {
                    switchable,
                    rst_ref_pic_idx,
                    bank,
                }),
                ..*base_p
            };
            let core = self.header(&params)?;
            let (wns_delta, _) = match &mut wns {
                Some(wns) => wns,
                none => {
                    let (sse, frame) = self.restore(&core, u, (0, LrUnitType::WienerNs))?;
                    let delta = sse
                        .iter()
                        .zip(off)
                        .map(|(&a, &b)| a as i64 - b as i64)
                        .collect();
                    none.insert((delta, frame))
                }
            };
            let kinds: &[(LrUnitType, &[i64])] = if switchable {
                &[
                    (LrUnitType::PcWiener, pcd),
                    (LrUnitType::WienerNs, wns_delta),
                ]
            } else {
                &[(LrUnitType::WienerNs, wns_delta)]
            };
            let options = luma_options(u.coded.len(), kinds);
            let trial = self.decide(
                (&core, &params),
                &u.coded,
                &options,
                (off_bits, 0),
                self.lambda,
                &mut state.cdf_cache,
            )?;
            if taken.is_none() {
                taken = Some(
                    u.coded
                        .iter()
                        .map(|(_, unit)| trial.lr_on.get(unit) == Some(&LrUnitType::WienerNs))
                        .collect(),
                );
            }
            let (b, nb) = state.consider(trial, options);
            better |= b;
            non_off_better |= nb;
        }
        if let Some((_, frame)) = wns {
            let keep = better || (state.best.lr_on.is_empty() && non_off_better);
            self.keep_better(restored, ((0, LrUnitType::WienerNs), frame), keep);
        }
        Ok(taken.unwrap_or_default())
    }

    fn has_multiclass_temporal(&self, core: &FrameHeaderCore, temporal: &[u8]) -> bool {
        let Some(inter) = core.inter.as_ref() else {
            return false;
        };
        let view = self.refs.header_view();
        temporal.iter().any(|&pos| {
            inter
                .ref_frame_idx
                .get(usize::from(pos))
                .and_then(|&slot| view.valid_facts(slot as usize))
                .is_some_and(|f| f.lr_frame_filter_class_counts[0] > 1)
        })
    }

    fn rank_temporal_banks(
        &self,
        core: &FrameHeaderCore,
        (plane, temporal): (usize, &[u8]),
        (stats, unit_classes): (&[WienerStats], &[UnitClasses]),
        unit_weights: Option<&[u32]>,
        all_refs: bool,
        lambda: Lambda,
    ) -> Result<InlineVec<u8, 8>> {
        let limit = if all_refs { 2 } else { 1 };
        let Some(inter) = core.inter.as_ref() else {
            return Ok(InlineVec::empty(0));
        };
        let view = self.refs.header_view();
        let set = pc_wiener_filter_set_index(self.qindex);
        let n_coeffs = if plane == 0 {
            LUMA_COEFFS
        } else {
            CHROMA_COEFFS
        };
        let mut scored: Vec<(i128, u8)> = Vec::new();
        for &position in temporal {
            let Some(&slot_u32) = inter.ref_frame_idx.get(usize::from(position)) else {
                continue;
            };
            let slot = slot_u32 as usize;
            let Some(facts) = view.valid_facts(slot) else {
                continue;
            };
            let Some(ref_plane) = facts.lr_filter_plane(plane) else {
                continue;
            };
            let count = usize::from(facts.lr_frame_filter_class_counts[ref_plane]);
            let Some(taps) = view
                .lr_filter_taps(slot)
                .and_then(|pl| pl.get(ref_plane))
                .filter(|cls| cls.len() >= count && count > 0)
            else {
                let mut out = InlineVec::empty(0);
                for &p in temporal.iter().take(limit) {
                    let _ = out.push(p);
                }
                return Ok(out);
            };
            let (mut delta_sum, mut on_units) = (0i64, 0u32);
            if plane == 0 && count > 1 && !unit_classes.is_empty() {
                let table =
                    pc_wiener_subclass_table(count, set).map_err(coding("PC-Wiener subclasses"))?;
                for (u, uc) in unit_classes.iter().enumerate() {
                    let du: i128 = uc
                        .iter()
                        .map(|&(raw, ref s)| {
                            let sub =
                                usize::from(table.get(usize::from(raw)).copied().unwrap_or(0));
                            s.sse_delta(&taps[sub][..n_coeffs])
                        })
                        .sum();
                    if du < 0 {
                        let w = unit_weights.map_or(UNIT_WEIGHT_Q8, |ws| ws[u]);
                        delta_sum += scale_i64_q8(du as i64, w);
                        on_units += 1;
                    }
                }
            } else {
                let bank_taps = &taps[0][..n_coeffs];
                for (u, s) in stats.iter().enumerate() {
                    let du = s.sse_delta(bank_taps);
                    if du < 0 {
                        let w = unit_weights.map_or(UNIT_WEIGHT_Q8, |ws| ws[u]);
                        delta_sum += scale_i64_q8(du as i64, w);
                        on_units += 1;
                    }
                }
            }
            let cost = rd(delta_sum, Bits::whole(on_units + 3), lambda);
            if cost < 0 {
                scored.push((cost, position));
            }
        }
        crate::sort_small_by_key(&mut scored, |&(cost, pos)| (cost, pos));
        let mut out = InlineVec::empty(0);
        for &(_, pos) in scored.iter().take(limit) {
            let _ = out.push(pos);
        }
        Ok(out)
    }

    fn fit_luma_shortlist(
        &self,
        (stats, classes, unit_classes): (&[WienerStats], &[fit::WeightedStats], &UnitClassStats),
        taken: &[bool],
        unit_weights: Option<&[u32]>,
        counts: &[u8],
        preset: &PresetParams,
    ) -> Result<Vec<(i128, WienerNsFrameFilterBank)>> {
        let mut candidates: Vec<(i128, WienerNsFrameFilterBank)> = Vec::new();
        if let Some(single) = self.fit(&sum_taken_weighted(stats, taken, unit_weights), 0)? {
            candidates.push(single);
        }
        if classes.is_empty() || counts.is_empty() {
            return Ok(candidates);
        }
        let view = &self.seq.filter;
        let refs = self.lr_refs();
        let ref_slice = refs.plane(0);
        let set = pc_wiener_filter_set_index(self.qindex);
        let ranked = self.fit_classes_fast(classes, counts)?;
        let refine_limit = if self.fast_level == 0 { 2 } else { 1 };
        let allow_lossy = matches!(self.kind, FrameKind::Mid | FrameKind::Leaf);
        let mut initial_multi: Vec<(i128, u8, WienerNsFrameFilterBank)> = Vec::new();
        for mut entry in ranked.into_iter().take(refine_limit) {
            if let Some((cost, bank)) = fit::match_multi_class(
                &entry.merged,
                &mut entry.classes,
                0,
                ref_slice,
                view,
                self.lambda,
                allow_lossy,
            )? {
                initial_multi.push((cost, entry.count, bank));
            }
        }
        crate::sort_small_by_key(&mut initial_multi, |&(cost, count, _)| (cost, count));
        let em_passes = if self.fast_level == 0 && preset.wiener_ns_classes >= 8 {
            2
        } else {
            0
        };
        for (cur_cost, count, mut cur_bank) in initial_multi {
            candidates.push((cur_cost, cur_bank));
            if em_passes > 0 && !unit_classes.is_empty() {
                let mut cur_taken = taken.to_vec();
                for _ in 0..em_passes {
                    let cur_count = cur_bank.classes.len();
                    let table = pc_wiener_subclass_table(cur_count, set)
                        .map_err(coding("PC-Wiener subclasses"))?;
                    let mut next_taken = vec![false; unit_classes.len()];
                    let mut class_samples = vec![0u64; cur_count];
                    let mut merged = vec![fit::WeightedStats::new(LUMA_COEFFS); cur_count];
                    for (u, uc) in unit_classes.iter().enumerate() {
                        let du: i128 = uc
                            .iter()
                            .map(|&(raw, ref s)| {
                                let sub =
                                    usize::from(table.get(usize::from(raw)).copied().unwrap_or(0));
                                s.sse_delta(&cur_bank.classes[sub].coeffs)
                            })
                            .sum();
                        if du < 0 {
                            next_taken[u] = true;
                            let w = unit_weights.map_or(UNIT_WEIGHT_Q8, |ws| ws[u]);
                            for &(raw, ref s) in uc {
                                let sub =
                                    usize::from(table.get(usize::from(raw)).copied().unwrap_or(0));
                                merged[sub].add_weighted(s, w);
                                class_samples[sub] += s.samples;
                            }
                        }
                    }
                    if next_taken == cur_taken || !next_taken.contains(&true) {
                        break;
                    }
                    cur_taken = next_taken;
                    let active_subs = class_samples.iter().filter(|&&n| n > 0).count();
                    let target_count = DECODE_NUM_FILTER_CLASSES
                        .iter()
                        .copied()
                        .filter(|&c| usize::from(c) <= active_subs.max(1) && c <= count)
                        .max()
                        .unwrap_or(1);
                    let refit = if usize::from(target_count) == cur_count {
                        fit::fit_multi_class(&merged, 0, ref_slice, view, self.lambda, allow_lossy)?
                    } else if target_count > 1 {
                        let em_classes =
                            sum_unit_classes_weighted(unit_classes, &cur_taken, unit_weights);
                        self.fit_classes(&em_classes, &[target_count])?
                    } else {
                        self.fit(&sum_taken_weighted(stats, &cur_taken, unit_weights), 0)?
                    };
                    let Some((next_cost, next_bank)) = refit else {
                        break;
                    };
                    cur_bank = next_bank;
                    candidates.push((next_cost, cur_bank));
                }
            }
        }
        crate::sort_small_by_key(&mut candidates, |&(cost, _)| cost);
        let mut unique: Vec<(i128, WienerNsFrameFilterBank)> = Vec::new();
        for (cost, bank) in candidates {
            if !unique.iter().any(|(_, b)| bank_taps_eq(b, &bank)) {
                unique.push((cost, bank));
                if unique.len() == 2 {
                    break;
                }
            }
        }
        Ok(unique)
    }

    /// `best` with the cheapest Wiener-NS filter of U and then of V, each
    /// against keeping the plane off; every other unit keeps its type. The
    /// chroma units have the size of `luma_unit` at chroma scale, but at least
    /// the stripe height and superblock bound (§ 6.17.7.7), or a larger one of
    /// `preset.lr_chroma_unit_sizes`.
    #[inline(never)]
    pub(super) fn restoration_chroma_rd(
        &self,
        best: Choice,
        preset: &PresetParams,
        luma_unit: u32,
        restored: &mut Vec<Restored>,
    ) -> Result<Choice> {
        let filter = self.seq.filter;
        if preset.wiener_ns_chroma == 0 || filter.lr_uv_wiener_nonsep_disabled || !self.has_chroma()
        {
            return Ok(best);
        }
        if self.few_coded_units() || (self.fast_level == 1 && self.kind == FrameKind::Leaf) {
            return Ok(best);
        }
        let temporal = self.temporal_banks(self.first_pass, 1, preset.wiener_ns_all_refs);
        if self.fast_level >= 2 && temporal.is_empty() {
            return Ok(best);
        }
        let format = self.info.pixel_format();
        let shift = format.subsampling_x().max(format.subsampling_y());
        let chroma_unit = self.min_chroma_unit(luma_unit);
        if (chroma_unit << shift) > 512
            || !units_fit_tiles(
                self.first_pass,
                (chroma_unit << shift).max(best.params.lr_luma_unit_size.unwrap_or(0)),
            )
        {
            return Ok(best);
        }
        let chroma_lambda = self.chroma_lambda(preset);
        let mask = self
            .recorder
            .lr_sample_mask(self.seq, self.first_pass)
            .map_err(coding("LR sample mask"))?;
        let off_bits = self
            .header(&FrameFilterParams {
                lr_luma_unit_size: None,
                lr_luma_wiener_ns: None,
                lr_chroma_unit_size: None,
                lr_chroma_wiener_ns: [None; 2],
                ..best.params
            })?
            .consumed_bits;
        let original = best.params;
        let mut current = best;
        if current.lr_on.is_empty() {
            current.params.lr_luma_unit_size = None;
            current.params.lr_luma_wiener_ns = None;
        }
        current.params.lr_chroma_unit_size = Some(chroma_unit);
        let (start, luma_weighted) = (current.params, current.weighted_distortion);
        let mut cdf_cache = LrCdfCache::default();
        let mut stats_cache: Option<[Vec<WienerStats>; 2]> = None;
        let mut chroma_weights_cache: Option<Option<Vec<u32>>> = None;
        let mut chosen = [Vec::new(), Vec::new()];
        let mut best_non_off: [Option<(i128, FrameWienerNs, Vec<i64>)>; 2] = [None, None];
        for plane in 1..3 {
            let fixed_raw = current.distortion;
            let fixed_weighted = current.weighted_distortion;
            let mut before: Option<(Units, Vec<u64>)> = None;
            let mut try_bank = |rst_ref_pic_idx, bank| -> Result<Vec<bool>> {
                let mut params = current.params;
                let wns_choice = choice(rst_ref_pic_idx, &bank);
                params.lr_chroma_wiener_ns[plane - 1] = Some(wns_choice);
                let core = self.header(&params)?;
                let (units, before) = match &mut before {
                    Some(before) => before,
                    none => {
                        let units = Units::new(self.seq, &core, self.info)?;
                        let sse = units.sse(Some(plane), |regions| {
                            Ok(self.frames.weighted_sse(Stage::Filtered, regions))
                        })?;
                        none.insert((units, sse))
                    }
                };
                let kind = (plane, LrUnitType::WienerNs);
                let (on, frame) = self.restore(&core, units, kind)?;
                let deltas: Vec<i64> = units
                    .of_plane(plane)
                    .into_iter()
                    .map(|index| on[index] as i64 - before[index] as i64)
                    .collect();
                let mut all = [&[][..]; 2];
                all[plane - 1] = &deltas;
                let trial = self.decide(
                    (&core, &params),
                    &units.coded,
                    &chroma_options(&units.coded, &current.lr_on, all),
                    (off_bits, fixed_weighted),
                    chroma_lambda,
                    &mut cdf_cache,
                )?;
                let raw_distortion = fixed_raw.saturating_add(trial.distortion - fixed_weighted);
                let taken: Vec<bool> = units
                    .coded
                    .iter()
                    .filter(|(_, unit)| unit.plane == plane)
                    .map(|(_, unit)| trial.lr_on.contains_key(unit))
                    .collect();
                let any_on = taken.contains(&true);
                let non_off_better = any_on
                    && trial.distortion < fixed_weighted
                    && best_non_off[plane - 1]
                        .as_ref()
                        .is_none_or(|(c, _, _)| trial.cost < *c);
                if non_off_better {
                    best_non_off[plane - 1] = Some((trial.cost, wns_choice, deltas.clone()));
                }
                let better =
                    trial.cost < current.cost && any_on && trial.distortion < fixed_weighted;
                let keep = better
                    || (current.params.lr_chroma_wiener_ns[plane - 1].is_none() && non_off_better);
                if better {
                    current = Choice {
                        distortion: raw_distortion,
                        ..trial
                    };
                    chosen[plane - 1] = deltas;
                }
                self.keep_better(restored, (kind, frame), keep);
                Ok(taken)
            };
            if self.fast_level >= 2 {
                for &index in &*temporal {
                    try_bank(Some(index), empty_bank())?;
                }
                continue;
            }
            let all_stats = if let Some(cached) = stats_cache.as_ref() {
                cached
            } else {
                #[cfg(test)]
                super::record_trial(self.trial_counts.as_ref(), |c| &c.wiener_fits);
                let zero = one_class_bank(0, false, &[0; CHROMA_COEFFS])?;
                let probe = self.header(&FrameFilterParams {
                    lr_chroma_wiener_ns: [Some(choice(None, &zero)); 2],
                    ..start
                })?;
                let units = Units::new(self.seq, &probe, self.info)?;
                let input = (&self.frames, self.pool);
                chroma_weights_cache = Some(self.plane_unit_weights(&units, 1));
                stats_cache.insert(chroma_stats_masked(
                    input,
                    mask.as_ref(),
                    &units,
                    [plane == 1, true],
                )?)
            };
            let chroma_weights = chroma_weights_cache.as_ref().and_then(Option::as_deref);
            let stats = &all_stats[plane - 1];
            let ranked_temporal = self.rank_temporal_banks(
                self.first_pass,
                (plane, &temporal),
                (stats, &[]),
                chroma_weights,
                preset.wiener_ns_all_refs,
                chroma_lambda,
            )?;
            for &index in &*ranked_temporal {
                try_bank(Some(index), empty_bank())?;
            }
            let mut taken = vec![true; stats.len()];
            for _ in 0..preset.wiener_ns_chroma {
                let Some((_, bank)) = self.fit_with_lambda(
                    &sum_taken_weighted(stats, &taken, chroma_weights),
                    plane,
                    chroma_lambda,
                )?
                else {
                    break;
                };
                let next_taken = try_bank(None, bank)?;
                if next_taken == taken || !next_taken.contains(&true) {
                    break;
                }
                taken = next_taken;
            }
        }
        if current.params.lr_chroma_wiener_ns == [None; 2] {
            let any_seed = best_non_off.iter().any(Option::is_some);
            if !any_seed {
                current.params = original;
                return Ok(current);
            }
            let mut seed_params = start;
            let mut seed_deltas = [Vec::new(), Vec::new()];
            for (p, slot) in best_non_off.into_iter().enumerate() {
                if let Some((_, wns_choice, deltas)) = slot {
                    seed_params.lr_chroma_wiener_ns[p] = Some(wns_choice);
                    seed_deltas[p] = deltas;
                }
            }
            let seed_core = self.header(&seed_params)?;
            let (_, seed_coded) = coded_units(self.seq, &seed_core)?;
            let seed_opts = chroma_options(
                &seed_coded,
                &current.lr_on,
                seed_deltas.each_ref().map(Vec::as_slice),
            );
            let mut base_off = current;
            base_off.params = original;
            let seed_choice = Choice {
                cost: i128::MAX,
                distortion: base_off.distortion,
                weighted_distortion: base_off.weighted_distortion,
                params: seed_params,
                lr_on: base_off.lr_on.clone(),
            };
            return self.widen_from_seed(
                base_off,
                (seed_choice, &seed_coded, &seed_opts),
                (1, preset.lr_chroma_unit_sizes),
                (off_bits, luma_weighted),
                chroma_lambda,
                &mut cdf_cache,
            );
        }
        let (_, coded) = coded_units(self.seq, &self.header(&current.params)?)?;
        let options = chroma_options(&coded, &current.lr_on, chosen.each_ref().map(Vec::as_slice));
        self.widen(
            current,
            (&coded, &options),
            (1, preset.lr_chroma_unit_sizes),
            (off_bits, luma_weighted),
            chroma_lambda,
            &mut cdf_cache,
        )
    }

    /// `best`, whose units `coded` chose from `options`, or its filters with units
    /// of the `plane` type (0 luma, 1 chroma) of up to `sizes` sizes, each twice as
    /// large as the one before, whichever costs least. With frame filters, the
    /// restored samples do not depend on the unit size (§ 7.20), so the error
    /// changes of a larger unit are the sums over the units that it covers.
    fn widen(
        &self,
        best: Choice,
        (coded, options): (&[CodedUnit], &Options),
        (plane, sizes): (usize, u8),
        (off_bits, distortion): (u64, i64),
        chroma_lambda: Lambda,
        cdfs: &mut LrCdfCache,
    ) -> Result<Choice> {
        let seed_params = best.params;
        self.widen_steps(
            best,
            (&seed_params, coded, options),
            (plane, sizes),
            (off_bits, distortion),
            chroma_lambda,
            cdfs,
        )
    }

    fn widen_from_seed(
        &self,
        best: Choice,
        (seed, coded, options): (Choice, &[CodedUnit], &Options),
        (plane, sizes): (usize, u8),
        (off_bits, distortion): (u64, i64),
        chroma_lambda: Lambda,
        cdfs: &mut LrCdfCache,
    ) -> Result<Choice> {
        self.widen_steps(
            best,
            (&seed.params, coded, options),
            (plane, sizes),
            (off_bits, distortion),
            chroma_lambda,
            cdfs,
        )
    }

    fn widen_steps(
        &self,
        mut best: Choice,
        (base, coded, options): (&FrameFilterParams, &[CodedUnit], &Options),
        (plane, sizes): (usize, u8),
        (off_bits, distortion): (u64, i64),
        chroma_lambda: Lambda,
        cdfs: &mut LrCdfCache,
    ) -> Result<Choice> {
        let format = self.info.pixel_format();
        let shift = match plane {
            0 => 0,
            _ => format.subsampling_x().max(format.subsampling_y()),
        };
        for step in 1..sizes {
            let mut params = *base;
            let size = match plane {
                0 => &mut params.lr_luma_unit_size,
                _ => &mut params.lr_chroma_unit_size,
            };
            let Some(size) = size.as_mut() else {
                break;
            };
            *size <<= step;
            let luma_equiv = *size << shift;
            let joint_ru = luma_equiv.max(params.lr_luma_unit_size.unwrap_or(0));
            if luma_equiv > 512 || !units_fit_tiles(self.first_pass, joint_ru) {
                break;
            }
            let Ok(core) = self.header(&params) else {
                break;
            };
            let (_, large) = coded_units(self.seq, &core)?;
            let options = merged_options((coded, options), &large, |of| {
                if of.min(1) == plane { 1 << step } else { 1 }
            });
            let trial = self.decide(
                (&core, &params),
                &large,
                &options,
                (off_bits, distortion),
                chroma_lambda,
                cdfs,
            )?;
            if trial.cost < best.cost || plane > 0 && force_large_chroma() {
                best = trial;
            }
        }
        Ok(best)
    }

    /// The frame with the `units` of `plane` all restored with `kind` in the
    /// frame `core`, whose restoration alone the decoder runs, and the squared
    /// error of these units.
    fn restore(
        &self,
        core: &FrameHeaderCore,
        units: &Units,
        (plane, kind): (usize, LrUnitType),
    ) -> Result<(Vec<u64>, ReconFrame)> {
        let mut restored = None;
        let sse = units.sse(Some(plane), |regions| {
            let (lr_on, choices) = (units.all(plane, kind), (&[][..], &[][..], None));
            let (sse, frame) = self.frames.trial(
                Stage::Filtered,
                core,
                choices,
                &lr_on,
                (regions, true),
                true,
            )?;
            restored = frame;
            Ok(sse)
        })?;
        let frame = restored.ok_or(Error::Unsupported {
            what: "a filter trial without its frame",
        })?;
        Ok((sse, frame))
    }

    /// Puts `new` in the place of the frame of its plane and type in `restored` if it is
    /// `better`, and gives the storage of the other one back.
    fn keep_better(&self, restored: &mut Vec<Restored>, new: Restored, better: bool) {
        let old = restored.iter_mut().find(|(kind, _)| *kind == new.0);
        let spare = match old {
            _ if !better => new.1,
            Some((_, old)) => core::mem::replace(old, new.1),
            None => return restored.push(new),
        };
        self.recycle(spare);
    }

    /// Keeps the frame that loop restoration leaves with the units `lr_on` of `params`,
    /// from the frames in `restored`: restoration never reads a restored sample
    /// (§ 7.20.2), so a unit has the same samples whatever the others do.
    pub(super) fn keep_restored(
        &mut self,
        params: &FrameFilterParams,
        lr_on: &BTreeMap<LrUnit, LrUnitType>,
        restored: &[Restored],
    ) -> Result<()> {
        let units = Units::new(self.seq, &self.header(params)?, self.info)?;
        let parts = restored.iter().map(|((plane, kind), frame)| {
            let units = units.coded.iter().zip(&units.blocks);
            let on = units
                .filter(|((_, unit), _)| unit.plane == *plane && lr_on.get(unit) == Some(kind));
            let blocks = on.flat_map(|(_, blocks)| blocks.iter().map(|block| block.rect));
            RestoredPart {
                frame,
                plane: *plane,
                rects: blocks.collect(),
            }
        });
        self.frames.assemble(&parts.collect::<Vec<_>>())
    }

    /// Candidate `rst_ref_pic_idx` values (§ 5.18.7.11) whose reference holds
    /// frame filters of `plane` (either chroma plane for chroma): only the
    /// primary reference when `all_refs` is false, or the primary reference
    /// followed by every other unique active reference slot when true.
    fn temporal_banks(
        &self,
        core: &FrameHeaderCore,
        plane: usize,
        all_refs: bool,
    ) -> InlineVec<u8, 8> {
        let mut out = InlineVec::empty(0);
        if core.frame_type != Some(FrameType::Inter) {
            return out;
        }
        let Some(inter) = core.inter.as_ref() else {
            return out;
        };
        let Some(num_refs) = inter.num_total_refs else {
            return out;
        };
        let view = self.refs.header_view();
        let mut seen_slots = 0u16;
        let mut push_ref = |position: u8| {
            if u32::from(position) >= num_refs {
                return;
            }
            let Some(&slot_u32) = inter.ref_frame_idx.get(usize::from(position)) else {
                return;
            };
            let slot = slot_u32 as usize;
            if slot >= 16 || (seen_slots & (1u16 << slot)) != 0 {
                return;
            }
            let Some(facts) = view.valid_facts(slot) else {
                return;
            };
            if facts.order_hint == RESTRICTED_ORDER_HINT {
                return;
            }
            let counts = facts.lr_frame_filter_class_counts;
            let held = if plane == 0 {
                counts[0] > 0
            } else {
                counts[1] > 0 || counts[2] > 0
            };
            if held {
                seen_slots |= 1u16 << slot;
                let _ = out.push(position);
            }
        };
        if let Some(primary) = self.refs.primary_ref_frame(core) {
            push_ref(primary);
        }
        if all_refs {
            for position in 0..num_refs.min(8) as u8 {
                push_ref(position);
            }
        }
        out
    }

    /// Each unit's cheapest candidate of `options` under the plane types of
    /// `core`, with the exact rate of the CDFs as they adapt in coding order,
    /// and the total cost and distortion change from `distortion` and the
    /// header bits above `off_bits`.
    fn decide(
        &self,
        (core, params): (&FrameHeaderCore, &FrameFilterParams),
        coded: &[CodedUnit],
        options: &Options,
        (off_bits, mut weighted_distortion): (u64, i64),
        chroma_lambda: Lambda,
        cdfs: &mut LrCdfCache,
    ) -> Result<Choice> {
        let tools: [FrameRestorationType; 3] = core::array::from_fn(|plane| {
            core.lr_params
                .as_ref()
                .and_then(|lr| lr.planes.get(plane))
                .map_or(FrameRestorationType::None, |p| p.restoration_type)
        });
        let header = core.consumed_bits.saturating_sub(off_bits);
        let mut cost = rd(weighted_distortion, Bits::whole(header as u32), self.lambda);
        let mut distortion = weighted_distortion;
        let mut lr_on = BTreeMap::new();
        cdfs.reset();
        for (&(layout, unit), candidates) in coded.iter().zip(options) {
            let tool = tools[unit.plane];
            let plane_lambda = if unit.plane == 0 {
                self.lambda
            } else {
                chroma_lambda
            };
            let mut pick: Option<(i128, Option<LrUnitType>, i64, i64)> = None;
            for &(kind, delta) in candidates {
                let mut bits = Bits::default();
                for &(symbol, value) in
                    &lr_unit_symbols(tool, unit.plane, kind).map_err(coding("lr unit"))?
                {
                    bits += symbol_cost(self.cdf(cdfs, layout, symbol)?, usize::from(value));
                }
                let weighted = weight_distortion(delta, plane_lambda, self.lambda);
                let value = rd(weighted, bits, self.lambda);
                if pick.is_none_or(|(best, _, _, _)| value < best) {
                    pick = Some((value, kind, delta, weighted));
                }
            }
            let Some((value, kind, delta, weighted)) = pick else {
                continue;
            };
            for &(symbol, on) in
                &lr_unit_symbols(tool, unit.plane, kind).map_err(coding("lr unit"))?
            {
                adapt_cdf_u16(self.cdf(cdfs, layout, symbol)?, Symbol::new(u8::from(on)))
                    .map_err(coding("lr CDF"))?;
            }
            cost += value;
            distortion += delta;
            weighted_distortion += weighted;
            if let Some(kind) = kind {
                lr_on.insert(unit, kind);
            }
        }
        Ok(Choice {
            cost,
            distortion,
            weighted_distortion,
            params: *params,
            lr_on,
        })
    }

    /// The CDF row of `symbol` in tile `tile`, starting from the frame's CDFs.
    fn cdf<'c>(
        &self,
        cdfs: &'c mut LrCdfCache,
        tile: usize,
        symbol: LrSymbol,
    ) -> Result<&'c mut [u16]> {
        let slot = lr_symbol_slot(symbol);
        if cdfs.initial[slot].is_none() {
            cdfs.initial[slot] = Some(self.start.lr_symbol_cdf(symbol).map_err(coding("lr CDF"))?);
        }
        let init = cdfs.initial[slot]
            .as_deref()
            .ok_or(Error::Unsupported { what: "an lr CDF" })?;
        if cdfs.tiles.len() <= tile {
            cdfs.tiles.resize_with(tile + 1, Default::default);
            cdfs.ready.resize(tile + 1, 0);
        }
        let bit = 1u8 << slot;
        let row = &mut cdfs.tiles[tile][slot];
        if (cdfs.ready[tile] & bit) == 0 {
            if row.len() == init.len() {
                row.copy_from_slice(init);
            } else {
                row.clear();
                row.extend_from_slice(init);
            }
            cdfs.ready[tile] |= bit;
        }
        Ok(row.as_mut_slice())
    }
}

const LR_SYMBOL_SLOTS: usize = 8;

const fn lr_symbol_slot(symbol: LrSymbol) -> usize {
    match symbol {
        LrSymbol::UsePcWiener => 0,
        LrSymbol::UseWienerNs => 1,
        LrSymbol::Flex { tool, plane } => 2 + (tool & 1) * 3 + if plane < 3 { plane } else { 2 },
    }
}

#[derive(Default)]
struct LrCdfCache {
    initial: [Option<Vec<u16>>; LR_SYMBOL_SLOTS],
    tiles: Vec<[Vec<u16>; LR_SYMBOL_SLOTS]>,
    ready: Vec<u8>,
}

impl LrCdfCache {
    fn reset(&mut self) {
        self.ready.fill(0);
    }
}

/// The normal equations of each luma unit, in [`Units`] order of the luma
/// units, on its visible samples, from the § 7.20.2 source samples.
#[cfg(test)]
fn luma_stats(input: StatsInput<'_>, units: &Units) -> Result<Vec<WienerStats>> {
    luma_stats_masked(input, None, units)
}

fn luma_stats_masked(
    (frames, pool): StatsInput<'_>,
    mask: Option<&LrSampleMask>,
    units: &Units,
) -> Result<Vec<WienerStats>> {
    map_tiles(pool, units.of_plane(0), |index| {
        let mut accumulator = [LumaAccumulator::new(frames.backend())];
        let one_class = |_, _| Some(0);
        frames.add_luma_unit_masked(&units.blocks[index], mask, &one_class, &mut accumulator)?;
        Ok(accumulator[0].take())
    })
}

/// The normal equations of each U and each V unit, in [`Units`] order of
/// the plane's units, on its visible samples, from the § 7.20.2 source
/// samples and the § 7.20.3 luma samples of its positions, which a U unit
/// and the V unit of the same position share.
#[cfg(test)]
fn chroma_stats(
    input: StatsInput<'_>,
    units: &Units,
    planes: [bool; 2],
) -> Result<[Vec<WienerStats>; 2]> {
    chroma_stats_masked(input, None, units, planes)
}

fn chroma_stats_masked(
    (frames, pool): StatsInput<'_>,
    mask: Option<&LrSampleMask>,
    units: &Units,
    planes: [bool; 2],
) -> Result<[Vec<WienerStats>; 2]> {
    let mismatch = || Error::Unsupported {
        what: "U and V restoration units of different geometry",
    };
    let (u, v) = (units.of_plane(1), units.of_plane(2));
    if u.len() != v.len() {
        return Err(mismatch());
    }
    let jobs: Vec<_> = u.into_iter().zip(v).collect();
    let pairs = map_tiles(pool, jobs, |(u, v)| {
        let (u_unit, v_unit) = (units.coded[u].1, units.coded[v].1);
        if (u_unit.tile, u_unit.row, u_unit.col) != (v_unit.tile, v_unit.row, v_unit.col)
            || units.blocks[u] != units.blocks[v]
        {
            return Err(mismatch());
        }
        frames.chroma_unit_stats_masked(&units.blocks[u], mask, planes)
    })?;
    let (u, v) = pairs.into_iter().map(|[u, v]| (u, v)).unzip();
    Ok([u, v])
}

type UnitClasses = Vec<(u8, WienerStats)>;
type UnitClassStats = Vec<UnitClasses>;

#[cfg(test)]
fn luma_class_stats(
    input: StatsInput<'_>,
    units: &Units,
    class: &(dyn Fn(usize, usize) -> Option<u8> + Sync),
    taken: Option<&[bool]>,
) -> Result<(Vec<WienerStats>, Vec<WienerStats>)> {
    let (singles, totals, unit_classes) =
        luma_class_stats_inner(input, None, units, class, taken, false)?;
    let _ = unit_classes;
    Ok((singles, totals))
}

fn luma_class_stats_cached(
    input: StatsInput<'_>,
    mask: Option<&LrSampleMask>,
    units: &Units,
    class: &(dyn Fn(usize, usize) -> Option<u8> + Sync),
    keep_units: bool,
) -> Result<(Vec<WienerStats>, Vec<WienerStats>, UnitClassStats)> {
    luma_class_stats_inner(input, mask, units, class, None, keep_units)
}

fn luma_unit_grid(coded: &[CodedUnit]) -> ((usize, usize), usize, Vec<usize>, usize) {
    let mut last = (0usize, 0usize);
    let luma: Vec<_> = coded
        .iter()
        .filter(|(_, u)| u.plane == 0)
        .map(|&(_, u)| {
            last = (last.0.max(u.row), last.1.max(u.col));
            u
        })
        .collect();
    let cols = last.1 + 1;
    let mut map = vec![0usize; (last.0 + 1) * cols];
    for (idx, u) in luma.iter().enumerate() {
        map[u.row * cols + u.col] = idx;
    }
    (last, cols, map, luma.len())
}

pub(super) fn merge_unit_stats(
    small_coded: &[CodedUnit],
    small_stats: &[WienerStats],
    large_coded: &[CodedUnit],
    ratio: usize,
) -> Vec<WienerStats> {
    let ratio = ratio.max(1);
    let (last, cols, map, count) = luma_unit_grid(large_coded);
    let mut out = vec![WienerStats::new(LUMA_COEFFS); count];
    for ((_, u), st) in small_coded
        .iter()
        .filter(|(_, u)| u.plane == 0)
        .zip(small_stats)
    {
        let (r, c) = ((u.row / ratio).min(last.0), (u.col / ratio).min(last.1));
        out[map[r * cols + c]].add(st);
    }
    out
}

pub(super) fn merge_unit_class_stats(
    small_coded: &[CodedUnit],
    small_stats: &[WienerStats],
    small_classes: &UnitClassStats,
    large_coded: &[CodedUnit],
    ratio: usize,
) -> (Vec<WienerStats>, Vec<WienerStats>, UnitClassStats) {
    let ratio = ratio.max(1);
    let singles = merge_unit_stats(small_coded, small_stats, large_coded, ratio);
    let (last, cols, map, count) = luma_unit_grid(large_coded);
    let mut merged: Vec<Vec<(u8, WienerStats)>> = vec![Vec::new(); count];
    let mut totals = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
    for ((_, u), uc) in small_coded
        .iter()
        .filter(|(_, u)| u.plane == 0)
        .zip(small_classes)
    {
        let (r, c) = ((u.row / ratio).min(last.0), (u.col / ratio).min(last.1));
        let dst = &mut merged[map[r * cols + c]];
        for &(raw, ref st) in uc {
            totals[usize::from(raw)].add(st);
            if let Some(entry) = dst.iter_mut().find(|(k, _)| *k == raw) {
                entry.1.add(st);
            } else {
                dst.push((raw, st.clone()));
            }
        }
    }
    (singles, totals, merged)
}

#[inline(never)]
fn sum_unit_classes_weighted(
    unit_classes: &[UnitClasses],
    taken: &[bool],
    unit_weights: Option<&[u32]>,
) -> Vec<fit::WeightedStats> {
    let mut totals = vec![fit::WeightedStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
    for (u, (per_unit, &keep)) in unit_classes.iter().zip(taken).enumerate() {
        if !keep {
            continue;
        }
        let w = unit_weights.map_or(UNIT_WEIGHT_Q8, |ws| ws[u]);
        for (class, stats) in per_unit {
            if let Some(total) = totals.get_mut(usize::from(*class)) {
                total.add_weighted(stats, w);
            }
        }
    }
    totals
}

/// The normal equations of each luma unit, in [`Units`] order of the luma
/// units, and of each § 7.20.4 class that `class` gives a luma sample's
/// `(x, y)` over the luma units `taken` (all when `None`). One worker-pool
/// job codes a row of units, using a sparse class accumulator table lazily
/// grown as distinct raw classes appear (`0..=255`).
fn luma_class_stats_inner(
    (frames, pool): StatsInput<'_>,
    mask: Option<&LrSampleMask>,
    units: &Units,
    class: &(dyn Fn(usize, usize) -> Option<u8> + Sync),
    taken: Option<&[bool]>,
    keep_units: bool,
) -> Result<(Vec<WienerStats>, Vec<WienerStats>, UnitClassStats)> {
    let luma_units = units.of_plane(0);
    let mut rows: Vec<Vec<(usize, usize)>> = Vec::new();
    for (index, &coded) in luma_units.iter().enumerate() {
        if taken.is_some_and(|taken| !taken.get(index).copied().unwrap_or(false)) {
            continue;
        }
        let (layout, unit) = units.coded[coded];
        match rows.last_mut() {
            Some(row)
                if row.last().is_some_and(|&(_, last)| {
                    let (prior_layout, prior) = units.coded[last];
                    prior_layout == layout && prior.row == unit.row
                }) =>
            {
                row.push((index, coded));
            }
            _ => rows.push(vec![(index, coded)]),
        }
    }
    let jobs = map_tiles(pool, rows, |row| {
        let mut lut = [u16::MAX; PC_WIENER_LUT_CLASSES];
        let mut raw_of: Vec<u8> = Vec::with_capacity(32);
        let mut accumulators: Vec<LumaAccumulator> = Vec::with_capacity(32);
        let mut totals = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
        let mut singles = Vec::with_capacity(row.len());
        let mut kept_units = Vec::with_capacity(if keep_units { row.len() } else { 0 });
        for (index, coded) in row {
            for block in &units.blocks[coded] {
                let (x0, y0) = (block.rect.x(), block.rect.y());
                let (w, h) = (block.rect.width(), block.rect.height());
                for y in (y0..y0 + h).step_by(CELL) {
                    for x in (x0..x0 + w).step_by(CELL) {
                        let raw = class(x, y).ok_or(Error::Unsupported {
                            what: "a luma sample without a PC-Wiener class",
                        })?;
                        if lut[usize::from(raw)] == u16::MAX {
                            lut[usize::from(raw)] = accumulators.len() as u16;
                            raw_of.push(raw);
                            accumulators.push(LumaAccumulator::new(frames.backend()));
                        }
                    }
                }
            }
            let remap = |x: usize, y: usize| class(x, y).map(|raw| lut[usize::from(raw)] as u8);
            frames.add_luma_unit_masked(&units.blocks[coded], mask, &remap, &mut accumulators)?;
            let mut single = WienerStats::new(LUMA_COEFFS);
            let mut unit_kept = Vec::new();
            for (slot, accumulator) in accumulators.iter_mut().enumerate() {
                if accumulator.is_empty() {
                    continue;
                }
                let raw = raw_of[slot];
                let stats = accumulator.take();
                single.add(&stats);
                totals[usize::from(raw)].add(&stats);
                if keep_units {
                    unit_kept.push((raw, stats));
                }
            }
            singles.push((index, single));
            if keep_units {
                kept_units.push((index, unit_kept));
            }
        }
        Ok((singles, totals, kept_units))
    })?;
    let mut singles = vec![WienerStats::new(LUMA_COEFFS); luma_units.len()];
    let mut totals = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
    let mut unit_classes_out = vec![Vec::new(); if keep_units { luma_units.len() } else { 0 }];
    for (row_singles, row_totals, row_kept) in jobs {
        for (index, single) in row_singles {
            singles[index] = single;
        }
        for (total, class) in totals.iter_mut().zip(&row_totals) {
            total.add(class);
        }
        for (index, kept) in row_kept {
            unit_classes_out[index] = kept;
        }
    }
    Ok((singles, totals, unit_classes_out))
}

/// Whether units of `size` luma samples end on every internal tile edge of
/// the frame `core` (§ 6.17.7.7 `check_ru_size`).
fn units_fit_tiles(core: &FrameHeaderCore, size: u32) -> bool {
    core.tile_info.as_ref().is_some_and(|tiles| {
        [&tiles.mi_col_starts[..], &tiles.mi_row_starts[..]]
            .iter()
            .all(|starts| {
                starts
                    .windows(2)
                    .take(starts.len().saturating_sub(2))
                    .all(|pair| ((pair[1] - pair[0]) * 4) % size == 0)
            })
    })
}

/// A plane choice of `bank`, or of the bank of reference `rst_ref_pic_idx`.
const fn choice(rst_ref_pic_idx: Option<u8>, bank: &WienerNsFrameFilterBank) -> FrameWienerNs {
    FrameWienerNs {
        switchable: false,
        rst_ref_pic_idx,
        bank: *bank,
    }
}

/// A zero luma Wiener-NS filter: with `RESTORE_PC_WIENER` disabled it gives
/// the luma unit layout a codable frame type before any bank is fitted.
pub(super) fn luma_probe() -> Result<FrameWienerNs> {
    Ok(choice(None, &one_class_bank(0, false, &[0; LUMA_COEFFS])?))
}

/// A bank without classes.
fn empty_bank() -> WienerNsFrameFilterBank {
    WienerNsFrameFilterBank {
        classes: splot_core::tile::InlineVec::default(),
    }
}

/// The Q8-weighted sum of the statistics of the units `taken`.
#[inline(never)]
fn sum_taken_weighted(
    stats: &[WienerStats],
    taken: &[bool],
    unit_weights: Option<&[u32]>,
) -> fit::WeightedStats {
    let mut total = fit::WeightedStats::new(stats.first().map_or(LUMA_COEFFS, WienerStats::len));
    for (u, (unit, _)) in stats
        .iter()
        .zip(taken)
        .enumerate()
        .filter(|&(_, (_, &on))| on)
    {
        let w = unit_weights.map_or(UNIT_WEIGHT_Q8, |ws| ws[u]);
        total.add_weighted(unit, w);
    }
    total
}

#[path = "loop_filter_wienerns_fit.rs"]
mod fit;
use fit::one_class_bank;

#[cfg(test)]
#[path = "loop_filter_wienerns_tests.rs"]
mod tests;
