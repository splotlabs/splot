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

use crate::encoder_syntax::{LrLayout, LrSourceBlock, LrSymbol, LrUnit, LrUnitType, ReconFrame};
use crate::headers::{FrameFilterParams, FrameWienerNs};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::DECODE_NUM_FILTER_CLASSES;
use splot_core::headers::frame::{
    FrameHeaderCore, FrameRestorationType, FrameType, RESTRICTED_ORDER_HINT,
    WienerNsFrameFilterBank,
};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::symbol::Symbol;
use splot_core::tile::InlineVec;
use splot_parallel::WorkerPool;
use splot_recon::{DecodedFrameInfo, PC_WIENER_LUT_CLASSES};

use super::ccso::rd;
use super::samples::{FilterFrames, Region, RestoredPart, Stage};
use super::{Search, coding};
use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;
use crate::kernels::wiener::{LumaAccumulator, WienerStats};
use crate::preset::{FrameKind, PresetParams};
use crate::rd::{Bits, symbol_cost};
use crate::tile_writer::filters::lr_unit_symbols;

/// `WIENER_NS_PREC_BITS`.
const PREC: f64 = 128.0;
/// Coefficients of a luma and of a chroma filter.
const LUMA_COEFFS: usize = 16;
const CHROMA_COEFFS: usize = 18;
/// Chroma coefficients that weigh chroma taps (`WIENER_NS_SHORT_COEFFS`).
const CHROMA_SHORT: usize = 6;
/// Denominator of the minimum relative plane-SSE reduction required for a
/// chroma Wiener-NS bank (`1 / CHROMA_MIN_GAIN_DENOM`).
const CHROMA_MIN_GAIN_DENOM: u128 = 100;

/// Whether `sse_gain` reduces `base_sse` by at least
/// `1 / CHROMA_MIN_GAIN_DENOM`.
const fn chroma_sse_enough(sse_gain: u64, base_sse: u64) -> bool {
    base_sse > 0 && (sse_gain as u128) * CHROMA_MIN_GAIN_DENOM >= base_sse as u128
}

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
    pub(super) params: FrameFilterParams,
    pub(super) lr_on: BTreeMap<LrUnit, LrUnitType>,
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
        let layouts = LrLayout::tiles(seq, core).map_err(coding("restoration layout"))?;
        let (mut coded, mut blocks) = (Vec::new(), Vec::new());
        for (index, layout) in layouts.iter().enumerate() {
            for unit in layout.all_units().map_err(coding("restoration layout"))? {
                blocks.push(
                    layout
                        .unit_sources(unit, info)
                        .map_err(coding("restoration unit"))?,
                );
                coded.push((index, unit));
            }
        }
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

/// The units every plane of the frame `core` codes, in coding order.
fn coded_units(seq: &SequenceHeader, core: &FrameHeaderCore) -> Result<Vec<CodedUnit>> {
    let layouts = LrLayout::tiles(seq, core).map_err(coding("restoration layout"))?;
    let units = layouts.iter().enumerate().map(|(index, layout)| {
        let units = layout.all_units().map_err(coding("restoration layout"))?;
        Ok(units.into_iter().map(move |unit| (index, unit)))
    });
    Ok(units
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

/// The type candidates of each unit, in [`Units`] order, with their squared
/// error change from restoration off.
type Options = Vec<Vec<(Option<LrUnitType>, i64)>>;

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

/// The options of the units `large` of the same planes with units `ratio(plane)` times
/// as large: the sums of those of the `coded` units that each covers. The last unit of a
/// row or a column of a tile takes a rest below half a unit (§ 5.20.10.4), so no unit
/// of `coded` is in two of `large`.
fn merged_options(
    (coded, options): (&[CodedUnit], &Options),
    large: &[CodedUnit],
    ratio: impl Fn(usize) -> usize,
) -> Result<Options> {
    let mut at = BTreeMap::new();
    let mut last = BTreeMap::new();
    for (index, (_, unit)) in large.iter().enumerate() {
        at.insert(*unit, index);
        let last = last.entry((unit.tile, unit.plane)).or_insert((0, 0));
        *last = (unit.row, unit.col).max(*last);
    }
    let mut merged = vec![Vec::new(); large.len()];
    for ((_, unit), options) in coded.iter().zip(options) {
        let ratio = ratio(unit.plane);
        let parent = last.get(&(unit.tile, unit.plane)).and_then(|last| {
            at.get(&LrUnit {
                row: (unit.row / ratio).min(last.0),
                col: (unit.col / ratio).min(last.1),
                ..*unit
            })
        });
        let parent: &mut Vec<_> =
            parent
                .and_then(|&index| merged.get_mut(index))
                .ok_or(Error::Unsupported {
                    what: "restoration units of different planes",
                })?;
        if parent.is_empty() {
            parent.clone_from(options);
        } else {
            for (sum, option) in parent.iter_mut().zip(options) {
                sum.1 += option.1;
            }
        }
    }
    Ok(merged)
}

/// A frame with every unit of a plane restored with one type, and both of these.
pub(super) type Restored = ((usize, LrUnitType), ReconFrame);

/// The frames whose restoration the normal equations of the units fit, and the
/// worker pool.
type StatsInput<'a> = (&'a FilterFrames<'a>, Option<&'a WorkerPool>);

impl Search<'_> {
    /// Whether `fast_filter_search` 1 fits no Wiener-NS filter to this inter
    /// frame: at most half of its 64x64 units have a coded block.
    fn few_coded_units(&self) -> bool {
        let units = self.recorder.single_set_cdef_indices(false);
        self.fast_level == 1
            && self.kind != FrameKind::Key
            && units.iter().flatten().count() * 2 <= units.len()
    }

    /// The luma PC-Wiener units that lower the SSE of the CDEF and CCSO output
    /// with the loop restoration of `params`. Adds the frame with all of them to
    /// `restored`.
    #[inline(never)]
    pub(super) fn restoration(
        &self,
        params: &FrameFilterParams,
        restored: &mut Vec<Restored>,
    ) -> Result<BTreeMap<LrUnit, LrUnitType>> {
        let core = self.header(params)?;
        let units = Units::new(self.seq, &core, self.info)?;
        let all: Vec<_> = units
            .coded
            .iter()
            .map(|&(_, unit)| (unit, LrUnitType::PcWiener))
            .collect();
        let off = units.sse(None, |regions| {
            Ok(self.frames.sse(Stage::Filtered, regions))
        })?;
        let kind = (0, LrUnitType::PcWiener);
        let (on, frame) = self.restore(&core, &units, kind)?;
        restored.push((kind, frame));
        let sse = on.into_iter().zip(off);
        let better = all.into_iter().zip(sse).filter(|(_, (on, off))| on < off);
        Ok(better.map(|(unit, _)| unit).collect())
    }

    /// Luma loop restoration of `pc` (PC-Wiener or Wiener-NS at `pc`'s luma
    /// unit size or a larger one of `preset.lr_unit_sizes`), whichever costs
    /// least, over the precomputed CDEF/CCSO output; restoration off returns no
    /// units. Each candidate runs the decoder's restoration alone on that
    /// output; the frames of the chosen types go to `restored`.
    #[inline(never)]
    pub(super) fn restoration_luma_rd(
        &self,
        pc: &FrameFilterParams,
        preset: &PresetParams,
        restored: &mut Vec<Restored>,
    ) -> Result<Choice> {
        let filter = self.seq.filter;
        let luma_off = &FrameFilterParams {
            lr_luma_unit_size: None,
            ..*pc
        };
        let pc = if filter.lr_pc_wiener_disabled && filter.lr_wiener_nonsep_disabled {
            luma_off
        } else {
            pc
        };
        let core = self.header(pc)?;
        let units = Units::new(self.seq, &core, self.info)?;
        let input = (&self.frames, self.pool);
        let off_bits = self
            .header(&FrameFilterParams {
                lr_luma_unit_size: None,
                ..*pc
            })?
            .consumed_bits;
        let off_sse = units.sse(None, |regions| {
            Ok(self.frames.sse(Stage::Filtered, regions))
        })?;
        let deltas = |core: &FrameHeaderCore, kind| -> Result<(Vec<i64>, ReconFrame)> {
            let (sse, frame) = self.restore(core, &units, (0, kind))?;
            let change = sse.iter().zip(&off_sse);
            Ok((change.map(|(&a, &b)| a as i64 - b as i64).collect(), frame))
        };
        let pc_off = filter.lr_pc_wiener_disabled;
        let pc_delta = if pc_off {
            Vec::new()
        } else {
            let (delta, frame) = deltas(&core, LrUnitType::PcWiener)?;
            restored.push(((0, LrUnitType::PcWiener), frame));
            delta
        };
        let luma_options = |kinds: &[(LrUnitType, &[i64])]| -> Options {
            (0..units.coded.len())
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
        };
        let mut best = Choice {
            cost: 0,
            distortion: 0,
            params: *pc,
            lr_on: BTreeMap::new(),
        };
        let mut best_options = Options::new();
        let mut consider = |choice: Choice, options: Options| {
            let better = choice.cost < best.cost;
            if better {
                (best, best_options) = (choice, options);
            }
            better
        };
        let mut cdf_cache = LrCdfCache::default();
        if !pc_off {
            let options = luma_options(&[(LrUnitType::PcWiener, &pc_delta)]);
            let trial = self.decide(
                (&core, pc),
                &units.coded,
                &options,
                (off_bits, 0),
                &mut cdf_cache,
            )?;
            consider(trial, options);
        }
        let wiener = |rst_ref_pic_idx, bank, switchable| FrameFilterParams {
            lr_luma_wiener_ns: Some(FrameWienerNs {
                switchable,
                rst_ref_pic_idx,
                bank,
            }),
            ..*pc
        };
        let mut try_bank = |rst_ref_pic_idx, bank: WienerNsFrameFilterBank| -> Result<Vec<bool>> {
            let mut wns = None;
            let (mut taken, mut better) = (None, false);
            for switchable in [true, false] {
                if switchable && pc_off {
                    continue;
                }
                let params = wiener(rst_ref_pic_idx, bank, switchable);
                let core = self.header(&params)?;
                let (wns_delta, _) = match &mut wns {
                    Some(wns) => wns,
                    none => none.insert(deltas(&core, LrUnitType::WienerNs)?),
                };
                let kinds: &[(LrUnitType, &[i64])] = if switchable {
                    &[
                        (LrUnitType::PcWiener, &pc_delta),
                        (LrUnitType::WienerNs, wns_delta),
                    ]
                } else {
                    &[(LrUnitType::WienerNs, wns_delta)]
                };
                let options = luma_options(kinds);
                let trial = self.decide(
                    (&core, &params),
                    &units.coded,
                    &options,
                    (off_bits, 0),
                    &mut cdf_cache,
                )?;
                if taken.is_none() {
                    taken = Some(
                        units
                            .coded
                            .iter()
                            .map(|(_, unit)| trial.lr_on.get(unit) == Some(&LrUnitType::WienerNs))
                            .collect(),
                    );
                }
                better |= consider(trial, options);
            }
            if let Some((_, frame)) = wns {
                self.keep_better(restored, ((0, LrUnitType::WienerNs), frame), better);
            }
            Ok(taken.unwrap_or_default())
        };
        if !filter.lr_wiener_nonsep_disabled {
            for &index in &*self.temporal_banks(&core, 0, preset.wiener_ns_all_refs) {
                try_bank(Some(index), empty_bank())?;
            }
            if self.fast_level < 2 && !self.few_coded_units() {
                #[cfg(test)]
                super::record_trial(self.trial_counts.as_ref(), |c| &c.wiener_fits);
                let counts: Vec<u8> = DECODE_NUM_FILTER_CLASSES
                    .iter()
                    .copied()
                    .filter(|&count| count > 1 && count <= preset.wiener_ns_classes)
                    .collect();
                let map = if counts.is_empty() || preset.wiener_ns == 0 {
                    None
                } else {
                    Some(self.frames.pc_wiener_classes(&core)?)
                };
                let (stats, mut classes, unit_classes) = match &map {
                    Some(map) => {
                        let (singles, classes, unit_classes) = luma_class_stats_cached(
                            input,
                            &units,
                            &|x, y| map.class(x, y),
                            preset.wiener_ns > 1,
                        )?;
                        (singles, Some(classes), unit_classes)
                    }
                    None => (luma_stats(input, &units)?, None, Vec::new()),
                };
                let mut taken = vec![true; stats.len()];
                for pass in 0..preset.wiener_ns {
                    let mut pick = self.fit(&sum_taken(&stats, &taken), 0)?;
                    if !unit_classes.is_empty() && pass > 0 {
                        classes = Some(sum_unit_classes(&unit_classes, &taken));
                    }
                    if let Some(classes) = &classes
                        && let Some((cost, bank)) = self.fit_classes(classes, &counts)?
                        && pick.as_ref().is_none_or(|(single, _)| cost < *single)
                    {
                        pick = Some((cost, bank));
                    }
                    let Some((_, bank)) = pick else {
                        break;
                    };
                    let next_taken = try_bank(None, bank)?;
                    if next_taken == taken || !next_taken.contains(&true) {
                        break;
                    }
                    taken = next_taken;
                }
            }
        }
        if best.lr_on.is_empty() {
            return Ok(best);
        }
        self.widen(
            best,
            (&units.coded, &best_options),
            (0, preset.lr_unit_sizes),
            (off_bits, 0),
            &mut cdf_cache,
        )
    }

    /// `best` with the cheapest Wiener-NS filter of U and then of V, each
    /// against keeping the plane off; every other unit keeps its type. The
    /// chroma units have the size of `luma_unit` at chroma scale, but at least
    /// the stripe height (§ 6.17.7.7), or a larger one of
    /// `preset.lr_chroma_unit_sizes`. The frames of the chosen filters go to
    /// `restored`.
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
        let chroma_unit = (luma_unit >> shift).max(64 >> format.subsampling_y());
        if !units_fit_tiles(self.first_pass, chroma_unit << shift) {
            return Ok(best);
        }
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
        let start = current.clone();
        let mut cdf_cache = LrCdfCache::default();
        let mut stats_cache: Option<[Vec<WienerStats>; 2]> = None;
        let mut chosen = [Vec::new(), Vec::new()];
        for plane in 1..3 {
            let fixed_distortion = current.distortion;
            let mut before: Option<(Units, Vec<u64>)> = None;
            let mut try_bank = |rst_ref_pic_idx, bank| -> Result<Vec<bool>> {
                let mut params = current.params;
                params.lr_chroma_wiener_ns[plane - 1] = Some(choice(rst_ref_pic_idx, &bank));
                let core = self.header(&params)?;
                let (units, before) = match &mut before {
                    Some(before) => before,
                    none => {
                        let units = Units::new(self.seq, &core, self.info)?;
                        let sse = units.sse(Some(plane), |regions| {
                            Ok(self.frames.sse(Stage::Filtered, regions))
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
                    (off_bits, fixed_distortion),
                    &mut cdf_cache,
                )?;
                let taken = units
                    .coded
                    .iter()
                    .filter(|(_, unit)| unit.plane == plane)
                    .map(|(_, unit)| trial.lr_on.contains_key(unit))
                    .collect();
                let plane_gain = fixed_distortion.saturating_sub(trial.distortion).max(0) as u64;
                let better =
                    trial.cost < current.cost && chroma_sse_enough(plane_gain, before.iter().sum());
                if better {
                    current = trial;
                    chosen[plane - 1] = deltas;
                }
                self.keep_better(restored, (kind, frame), better);
                Ok(taken)
            };
            for &index in &*temporal {
                try_bank(Some(index), empty_bank())?;
            }
            if self.fast_level >= 2 {
                continue;
            }
            let all_stats = if let Some(stats) = stats_cache.as_ref() {
                stats
            } else {
                #[cfg(test)]
                super::record_trial(self.trial_counts.as_ref(), |c| &c.wiener_fits);
                let zero = one_class_bank(0, false, &[0; CHROMA_COEFFS])?;
                let probe = self.header(&FrameFilterParams {
                    lr_chroma_wiener_ns: [Some(choice(None, &zero)); 2],
                    ..start.params
                })?;
                let units = Units::new(self.seq, &probe, self.info)?;
                let input = (&self.frames, self.pool);
                stats_cache.insert(chroma_stats(input, &units, [plane == 1, true])?)
            };
            let stats = &all_stats[plane - 1];
            let mut taken = vec![true; stats.len()];
            for _ in 0..preset.wiener_ns_chroma {
                let Some((_, bank)) = self.fit(&sum_taken(stats, &taken), plane)? else {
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
            current.params = original;
            return Ok(current);
        }
        let coded = coded_units(self.seq, &self.header(&current.params)?)?;
        let options = chroma_options(&coded, &start.lr_on, chosen.each_ref().map(Vec::as_slice));
        self.widen(
            current,
            (&coded, &options),
            (1, preset.lr_chroma_unit_sizes),
            (off_bits, start.distortion),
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
        mut best: Choice,
        (coded, options): (&[CodedUnit], &Options),
        (plane, sizes): (usize, u8),
        (off_bits, distortion): (u64, i64),
        cdfs: &mut LrCdfCache,
    ) -> Result<Choice> {
        let base = best.params;
        let format = self.info.pixel_format();
        let shift = match plane {
            0 => 0,
            _ => format.subsampling_x().max(format.subsampling_y()),
        };
        for step in 1..sizes {
            let mut params = base;
            let size = match plane {
                0 => &mut params.lr_luma_unit_size,
                _ => &mut params.lr_chroma_unit_size,
            };
            let Some(size) = size.as_mut() else {
                break;
            };
            *size <<= step;
            if *size << shift > 512 || !units_fit_tiles(self.first_pass, *size << shift) {
                break;
            }
            let core = self.header(&params)?;
            let large = coded_units(self.seq, &core)?;
            let options = merged_options((coded, options), &large, |of| {
                if of.min(1) == plane { 1 << step } else { 1 }
            })?;
            let trial = self.decide(
                (&core, &params),
                &large,
                &options,
                (off_bits, distortion),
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
            let (sse, frame) =
                self.frames
                    .trial(Stage::Filtered, core, choices, &lr_on, (regions, true))?;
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
        self.frames.assemble(parts.collect())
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
        (off_bits, mut distortion): (u64, i64),
        cdfs: &mut LrCdfCache,
    ) -> Result<Choice> {
        let tools: [FrameRestorationType; 3] = core::array::from_fn(|plane| {
            core.lr_params
                .as_ref()
                .and_then(|lr| lr.planes.get(plane))
                .map_or(FrameRestorationType::None, |p| p.restoration_type)
        });
        let header = core.consumed_bits.saturating_sub(off_bits);
        let mut cost = rd(distortion, Bits::whole(header as u32), self.lambda);
        let mut lr_on = BTreeMap::new();
        cdfs.reset();
        for (&(layout, unit), candidates) in coded.iter().zip(options) {
            let tool = tools[unit.plane];
            let mut pick: Option<(i128, Option<LrUnitType>, i64)> = None;
            for &(kind, delta) in candidates {
                let mut bits = Bits::default();
                for &(symbol, value) in
                    &lr_unit_symbols(tool, unit.plane, kind).map_err(coding("lr unit"))?
                {
                    bits += symbol_cost(self.cdf(cdfs, layout, symbol)?, usize::from(value));
                }
                let value = rd(delta, bits, self.lambda);
                if pick.is_none_or(|(best, _, _)| value < best) {
                    pick = Some((value, kind, delta));
                }
            }
            let Some((value, kind, delta)) = pick else {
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
            if let Some(kind) = kind {
                lr_on.insert(unit, kind);
            }
        }
        Ok(Choice {
            cost,
            distortion,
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
fn luma_stats((frames, pool): StatsInput<'_>, units: &Units) -> Result<Vec<WienerStats>> {
    map_tiles(pool, units.of_plane(0), |index| {
        let mut accumulator = [LumaAccumulator::new(frames.backend())];
        let one_class = |_, _| Some(0);
        frames.add_luma_unit(&units.blocks[index], &one_class, &mut accumulator)?;
        Ok(accumulator[0].take())
    })
}

/// The normal equations of each U and each V unit, in [`Units`] order of
/// the plane's units, on its visible samples, from the § 7.20.2 source
/// samples and the § 7.20.3 luma samples of its positions, which a U unit
/// and the V unit of the same position share.
fn chroma_stats(
    (frames, pool): StatsInput<'_>,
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
        frames.chroma_unit_stats(&units.blocks[u], planes)
    })?;
    let (u, v) = pairs.into_iter().map(|[u, v]| (u, v)).unzip();
    Ok([u, v])
}

type UnitClassStats = Vec<Vec<(u8, WienerStats)>>;

#[cfg(test)]
fn luma_class_stats(
    input: StatsInput<'_>,
    units: &Units,
    class: &(dyn Fn(usize, usize) -> Option<u8> + Sync),
    taken: Option<&[bool]>,
) -> Result<(Vec<WienerStats>, Vec<WienerStats>)> {
    let (singles, totals, unit_classes) =
        luma_class_stats_inner(input, units, class, taken, false)?;
    let _ = unit_classes;
    Ok((singles, totals))
}

fn luma_class_stats_cached(
    input: StatsInput<'_>,
    units: &Units,
    class: &(dyn Fn(usize, usize) -> Option<u8> + Sync),
    keep_units: bool,
) -> Result<(Vec<WienerStats>, Vec<WienerStats>, UnitClassStats)> {
    luma_class_stats_inner(input, units, class, None, keep_units)
}

fn sum_unit_classes(unit_classes: &[Vec<(u8, WienerStats)>], taken: &[bool]) -> Vec<WienerStats> {
    let mut totals = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
    for (per_unit, &keep) in unit_classes.iter().zip(taken) {
        if !keep {
            continue;
        }
        for (class, stats) in per_unit {
            if let Some(total) = totals.get_mut(usize::from(*class)) {
                total.add(stats);
            }
        }
    }
    totals
}

/// The normal equations of each luma unit, in [`Units`] order of the luma
/// units, and of each § 7.20.4 class that `class` gives a luma sample's
/// `(x, y)` over the luma units `taken` (all when `None`). One worker-pool
/// job codes a row of units, so the class sums stay one set per unit row.
fn luma_class_stats_inner(
    (frames, pool): StatsInput<'_>,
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
        let mut accumulators: Vec<_> = (0..PC_WIENER_LUT_CLASSES)
            .map(|_| LumaAccumulator::new(frames.backend()))
            .collect();
        let mut totals = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
        let mut singles = Vec::with_capacity(row.len());
        let mut kept_units = Vec::with_capacity(if keep_units { row.len() } else { 0 });
        for (index, coded) in row {
            frames.add_luma_unit(&units.blocks[coded], class, &mut accumulators)?;
            let mut single = WienerStats::new(LUMA_COEFFS);
            let mut unit_kept = Vec::new();
            for (class, accumulator) in accumulators.iter_mut().enumerate() {
                if accumulator.is_empty() {
                    continue;
                }
                let stats = accumulator.take();
                single.add(&stats);
                totals[class].add(&stats);
                if keep_units {
                    unit_kept.push((class as u8, stats));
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

/// The sum of the statistics of the units `taken`.
fn sum_taken(stats: &[WienerStats], taken: &[bool]) -> WienerStats {
    let mut total = WienerStats::new(stats.first().map_or(LUMA_COEFFS, WienerStats::len));
    for (unit, _) in stats.iter().zip(taken).filter(|&(_, &on)| on) {
        total.add(unit);
    }
    total
}

#[path = "loop_filter_wienerns_fit.rs"]
mod fit;
use fit::one_class_bank;

#[cfg(test)]
#[path = "loop_filter_wienerns_tests.rs"]
mod tests;
