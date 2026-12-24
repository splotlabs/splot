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
    LrLayout, LrSourceBlock, LrSymbol, LrUnit, LrUnitType, PcWienerClassMap,
};
use crate::headers::{FrameFilterParams, FrameWienerNs};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::DECODE_NUM_FILTER_CLASSES;
use splot_core::headers::frame::{FrameHeaderCore, FrameRestorationType, WienerNsFrameFilterBank};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::symbol::Symbol;
use splot_parallel::WorkerPool;
use splot_recon::{DecodedFrameInfo, PC_WIENER_LUT_CLASSES};

use super::ccso::rd;
use super::samples::{FilterFrames, Region, Stage};
use super::{FilterSyntax, Search, coding};
use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;
use crate::kernels::wiener::{LumaAccumulator, WienerStats};
use crate::preset::PresetParams;
use crate::rd::{Bits, symbol_cost};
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

/// One frame-level choice: its cost relative to restoration off, its filter
/// parameters and the type of each restoring unit.
#[derive(Clone)]
pub(super) struct Choice {
    pub(super) cost: i128,
    pub(super) params: FrameFilterParams,
    pub(super) lr_on: BTreeMap<LrUnit, LrUnitType>,
}

/// The restoration units of a frame in coding order, with the layout of
/// their tile and the blocks each filters.
struct Units {
    coded: Vec<(usize, LrUnit)>,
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

/// The type candidates of each unit, in [`Units`] order, with their squared
/// error change from restoration off.
type Options = Vec<Vec<(Option<LrUnitType>, i64)>>;

/// The frames whose restoration the normal equations of the units fit, and the
/// worker pool.
type StatsInput<'a> = (&'a FilterFrames<'a>, Option<&'a WorkerPool>);

impl Search<'_> {
    /// The luma PC-Wiener units that lower the SSE of `params` (whose loop
    /// restoration is on) with the CDEF and CCSO choices of `syntax`.
    #[inline(never)]
    pub(super) fn restoration(
        &self,
        params: &FrameFilterParams,
        syntax: &FilterSyntax,
    ) -> Result<BTreeMap<LrUnit, LrUnitType>> {
        let core = self.header(params)?;
        let units = Units::new(self.seq, &core, self.info)?;
        let choices = (&syntax.cdef_indices[..], &syntax.ccso_blocks[..], None);
        let sse = |lr_on: &[(LrUnit, LrUnitType)]| {
            units.sse(None, |regions| {
                let trial = self
                    .frames
                    .trial(Stage::Recon, &core, choices, lr_on, regions)?;
                Ok(trial.0)
            })
        };
        let all: Vec<_> = units
            .coded
            .iter()
            .map(|&(_, unit)| (unit, LrUnitType::PcWiener))
            .collect();
        let (off, on) = (sse(&[])?, sse(&all)?);
        let sse = on.into_iter().zip(off);
        let better = all.into_iter().zip(sse).filter(|(_, (on, off))| on < off);
        Ok(better.map(|(unit, _)| unit).collect())
    }

    /// Luma loop restoration of `pc` (PC-Wiener or Wiener-NS at `pc`'s luma
    /// unit size), whichever costs least, over the precomputed CDEF/CCSO
    /// output; restoration off returns no units. Each candidate runs the
    /// decoder's restoration alone on that output.
    #[inline(never)]
    pub(super) fn restoration_luma_rd(
        &self,
        pc: &FrameFilterParams,
        preset: &PresetParams,
        pc_classes: &mut Option<PcWienerClassMap>,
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
        let deltas = |params: &FrameFilterParams, units: &Units, plane, kind| -> Result<Vec<i64>> {
            let sse = self.restored_sse(&self.header(params)?, units, (plane, kind))?;
            Ok(sse
                .iter()
                .zip(&off_sse)
                .map(|(&a, &b)| a as i64 - b as i64)
                .collect())
        };
        let pc_off = filter.lr_pc_wiener_disabled;
        let pc_delta = if pc_off {
            Vec::new()
        } else {
            deltas(pc, &units, 0, LrUnitType::PcWiener)?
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
            params: *pc,
            lr_on: BTreeMap::new(),
        };
        let mut consider = |choice: Choice| -> bool {
            if choice.cost < best.cost {
                best = choice;
                true
            } else {
                false
            }
        };
        let mut cdf_cache = LrCdfCache::default();
        if !pc_off {
            let (cost, lr_on) = self.decide(
                &core,
                &units,
                &luma_options(&[(LrUnitType::PcWiener, &pc_delta)]),
                off_bits,
                &mut cdf_cache,
            )?;
            consider(Choice {
                cost,
                params: *pc,
                lr_on,
            });
        }
        let wiener = |rst_ref_pic_idx, bank, switchable| FrameFilterParams {
            lr_luma_wiener_ns: Some(FrameWienerNs {
                switchable,
                rst_ref_pic_idx,
                bank,
            }),
            ..*pc
        };
        let mut try_bank =
            |rst_ref_pic_idx, bank: WienerNsFrameFilterBank| -> Result<(Vec<bool>, Option<u64>)> {
                let wns_delta = deltas(
                    &wiener(rst_ref_pic_idx, bank, !pc_off),
                    &units,
                    0,
                    LrUnitType::WienerNs,
                )?;
                let mut taken = None;
                let mut best_gain = None;
                for switchable in [true, false] {
                    if switchable && pc_off {
                        continue;
                    }
                    let params = wiener(rst_ref_pic_idx, bank, switchable);
                    let kinds: &[(LrUnitType, &[i64])] = if switchable {
                        &[
                            (LrUnitType::PcWiener, &pc_delta),
                            (LrUnitType::WienerNs, &wns_delta),
                        ]
                    } else {
                        &[(LrUnitType::WienerNs, &wns_delta)]
                    };
                    let options = luma_options(kinds);
                    let (cost, lr_on) = self.decide(
                        &self.header(&params)?,
                        &units,
                        &options,
                        off_bits,
                        &mut cdf_cache,
                    )?;
                    let gain = (self.fast_level == 1 && rst_ref_pic_idx.is_some()).then(|| {
                        let pc_slice: &[i64] = if switchable { &pc_delta } else { &[] };
                        wiener_ns_sse_gain(&units, &lr_on, pc_slice, &wns_delta)
                    });
                    if taken.is_none() {
                        taken = Some(
                            units
                                .coded
                                .iter()
                                .map(|(_, unit)| lr_on.get(unit) == Some(&LrUnitType::WienerNs))
                                .collect(),
                        );
                    }
                    if consider(Choice {
                        cost,
                        params,
                        lr_on,
                    }) {
                        best_gain = gain;
                    }
                }
                Ok((taken.unwrap_or_default(), best_gain))
            };
        if !filter.lr_wiener_nonsep_disabled {
            let mut skip_luma_fit = self.fast_level >= 2;
            if let Some(index) = self.temporal_bank(&core, 0) {
                let (_, temporal_gain) = try_bank(Some(index), empty_bank())?;
                if self.fast_level == 1
                    && let Some(gain) = temporal_gain
                    && temporal_luma_enough(&units, &off_sse, gain)
                {
                    skip_luma_fit = true;
                }
            }
            if !skip_luma_fit {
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
                    if pc_classes.is_none() {
                        *pc_classes = Some(self.frames.pc_wiener_classes(&core)?);
                    }
                    pc_classes.as_ref()
                };
                let (stats, mut classes, unit_classes) = match map {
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
                    let next_taken = try_bank(None, bank)?.0;
                    if next_taken == taken || !next_taken.contains(&true) {
                        break;
                    }
                    taken = next_taken;
                }
            }
        }
        Ok(best)
    }

    /// Chroma Wiener-NS restoration search over `preset.lr_chroma_unit_sizes`
    /// starting from the winning luma restoration `best`.
    #[inline(never)]
    pub(super) fn restoration_chroma_rd(
        &self,
        mut best: Choice,
        preset: &PresetParams,
        base_luma_unit: u32,
    ) -> Result<Choice> {
        let filter = self.seq.filter;
        if preset.wiener_ns_chroma == 0 || filter.lr_uv_wiener_nonsep_disabled || !self.has_chroma()
        {
            return Ok(best);
        }
        let core = self.header(&best.params)?;
        let chroma_has_temporal = self.fast_level < 2
            || self.temporal_bank(&core, 1).is_some()
            || self.temporal_bank(&core, 2).is_some();
        if !chroma_has_temporal {
            return Ok(best);
        }
        let input = (&self.frames, self.pool);
        let off_bits = self
            .header(&FrameFilterParams {
                lr_luma_unit_size: None,
                lr_luma_wiener_ns: None,
                lr_chroma_unit_size: None,
                lr_chroma_wiener_ns: [None; 2],
                ..best.params
            })?
            .consumed_bits;
        let format = self.info.pixel_format();
        let shift = format.subsampling_x().max(format.subsampling_y());
        let luma_size = best.params.lr_luma_unit_size.unwrap_or(base_luma_unit);
        let size = (luma_size >> shift).max(64 >> format.subsampling_y());
        let base = best;
        best = self.chroma(base.clone(), input, (preset, off_bits), size)?;
        let chroma_sizes = if self.fast_level >= 2 {
            1
        } else {
            preset.lr_chroma_unit_sizes
        };
        for size in (1..chroma_sizes)
            .map(|k| size << k)
            .filter(|&size| size <= 512 >> shift)
        {
            let trial = self.chroma(base.clone(), input, (preset, off_bits), size)?;
            let restores = trial.params.lr_chroma_wiener_ns != [None; 2];
            if trial.cost < best.cost || force_large_chroma() && restores {
                best = trial;
            }
        }
        Ok(best)
    }

    /// `best` with the cheapest Wiener-NS filter of U and then of V, each
    /// against keeping the plane off; every other unit keeps its type. The
    /// chroma units are `chroma_size` (by default the luma units at chroma
    /// scale, but at least the stripe height) and must not cross a tile edge
    /// (§ 6.17.7.7).
    #[inline(never)]
    fn chroma(
        &self,
        mut best: Choice,
        input: StatsInput<'_>,
        (preset, off_bits): (&PresetParams, u64),
        chroma_size: u32,
    ) -> Result<Choice> {
        let format = self.info.pixel_format();
        let shift = format.subsampling_x().max(format.subsampling_y());
        let original = best.params;
        if !units_fit_tiles(self.first_pass, chroma_size << shift) {
            return Ok(best);
        }
        if best.lr_on.is_empty() {
            best.params.lr_luma_unit_size = None;
            best.params.lr_luma_wiener_ns = None;
        }
        best.params.lr_chroma_unit_size = Some(chroma_size);
        let probe = FrameFilterParams {
            lr_chroma_wiener_ns: [Some(choice(
                None,
                &one_class_bank(0, false, &[0; CHROMA_COEFFS])?,
            )); 2],
            ..best.params
        };
        let probe_units = Units::new(self.seq, &self.header(&probe)?, self.info)?;
        let forced = |units: &Units, lr_on: &BTreeMap<LrUnit, LrUnitType>, plane| -> Options {
            units
                .coded
                .iter()
                .map(|(_, unit)| {
                    let kind = lr_on.get(unit).copied();
                    if unit.plane == plane {
                        vec![(None, 0)]
                    } else {
                        vec![(kind, 0)]
                    }
                })
                .collect()
        };
        let base_params = FrameFilterParams {
            lr_chroma_wiener_ns: [None; 2],
            ..best.params
        };
        let base_units = Units::new(self.seq, &self.header(&base_params)?, self.info)?;
        let mut cdf_cache = LrCdfCache::default();
        let (mut cost, _) = self.decide(
            &self.header(&base_params)?,
            &base_units,
            &forced(&base_units, &best.lr_on, usize::MAX),
            off_bits,
            &mut cdf_cache,
        )?;
        let mut current = Choice {
            cost,
            params: base_params,
            lr_on: best.lr_on.clone(),
        };
        let mut stats_cache: Option<[Vec<WienerStats>; 2]> = None;
        for plane in 1..3 {
            let mut before: Option<Vec<u64>> = None;
            let mut try_bank = |rst_ref_pic_idx, bank| -> Result<(Vec<bool>, bool)> {
                let mut params = current.params;
                params.lr_chroma_wiener_ns[plane - 1] = Some(choice(rst_ref_pic_idx, &bank));
                let core = self.header(&params)?;
                let units = Units::new(self.seq, &core, self.info)?;
                let on = self.restored_sse(&core, &units, (plane, LrUnitType::WienerNs))?;
                let before = match &mut before {
                    Some(before) => before,
                    none => none.insert(units.sse(Some(plane), |regions| {
                        Ok(self.frames.sse(Stage::Filtered, regions))
                    })?),
                };
                let mut options = forced(&units, &current.lr_on, plane);
                for (index, (_, unit)) in units.coded.iter().enumerate() {
                    if unit.plane == plane {
                        let delta = on[index] as i64 - before[index] as i64;
                        options[index].push((Some(LrUnitType::WienerNs), delta));
                    }
                }
                let (value, lr_on) =
                    self.decide(&core, &units, &options, off_bits, &mut cdf_cache)?;
                let taken = units
                    .coded
                    .iter()
                    .filter(|(_, unit)| unit.plane == plane)
                    .map(|(_, unit)| lr_on.contains_key(unit))
                    .collect();
                let skip = if value < cost {
                    let enough = self.fast_level == 1
                        && rst_ref_pic_idx.is_some()
                        && temporal_chroma_enough(&units, plane, &lr_on, before, &on);
                    cost = value;
                    current = Choice {
                        cost,
                        params,
                        lr_on,
                    };
                    enough
                } else {
                    false
                };
                Ok((taken, skip))
            };
            let mut skip_fit = self.fast_level >= 2;
            if let Some(index) = self.temporal_bank(&self.header(&base_params)?, plane) {
                let (_, enough) = try_bank(Some(index), empty_bank())?;
                if enough {
                    skip_fit = true;
                }
            }
            if skip_fit {
                continue;
            }
            let all_stats = if let Some(stats) = stats_cache.as_ref() {
                stats
            } else {
                #[cfg(test)]
                super::record_trial(self.trial_counts.as_ref(), |c| &c.wiener_fits);
                stats_cache.insert(chroma_stats(input, &probe_units, [plane == 1, true])?)
            };
            let stats = &all_stats[plane - 1];
            let mut taken = vec![true; stats.len()];
            for _ in 0..preset.wiener_ns_chroma {
                let Some((_, bank)) = self.fit(&sum_taken(stats, &taken), plane)? else {
                    break;
                };
                let next_taken = try_bank(None, bank)?.0;
                if next_taken == taken || !next_taken.contains(&true) {
                    break;
                }
                taken = next_taken;
            }
        }
        if current.params.lr_chroma_wiener_ns == [None; 2] {
            best.params = original;
            return Ok(best);
        }
        Ok(current)
    }

    /// The squared error of the `units` of `plane`, all restored with `kind`
    /// in the frame `core`, whose restoration alone the decoder runs.
    fn restored_sse(
        &self,
        core: &FrameHeaderCore,
        units: &Units,
        (plane, kind): (usize, LrUnitType),
    ) -> Result<Vec<u64>> {
        units.sse(Some(plane), |regions| {
            let (lr_on, choices) = (units.all(plane, kind), (&[][..], &[][..], None));
            let trial = self
                .frames
                .trial(Stage::Filtered, core, choices, &lr_on, regions)?;
            Ok(trial.0)
        })
    }

    /// `rst_ref_pic_idx` of the primary reference when it holds frame
    /// filters of `plane` (either chroma plane for a chroma plane).
    fn temporal_bank(&self, core: &FrameHeaderCore, plane: usize) -> Option<u8> {
        let inter = core.inter.as_ref()?;
        let position = self.refs.primary_ref_frame(core)?;
        if u32::from(position) >= inter.num_total_refs? {
            return None;
        }
        let slot = *inter.ref_frame_idx.get(usize::from(position))? as usize;
        let counts = self
            .refs
            .header_view()
            .valid_facts(slot)?
            .lr_frame_filter_class_counts;
        let held = if plane == 0 {
            counts[0] > 0
        } else {
            counts[1] > 0 || counts[2] > 0
        };
        held.then_some(position)
    }

    /// Each unit's cheapest candidate of `options` under the plane types of
    /// `core`, with the exact rate of the CDFs as they adapt in coding order,
    /// and the total cost with the header bits above `off_bits`.
    fn decide(
        &self,
        core: &FrameHeaderCore,
        units: &Units,
        options: &Options,
        off_bits: u64,
        cdfs: &mut LrCdfCache,
    ) -> Result<(i128, BTreeMap<LrUnit, LrUnitType>)> {
        let tools: [FrameRestorationType; 3] = core::array::from_fn(|plane| {
            core.lr_params
                .as_ref()
                .and_then(|lr| lr.planes.get(plane))
                .map_or(FrameRestorationType::None, |p| p.restoration_type)
        });
        let header = core.consumed_bits.saturating_sub(off_bits);
        let mut cost = rd(0, Bits::whole(header as u32), self.lambda);
        let mut lr_on = BTreeMap::new();
        cdfs.reset();
        for (&(layout, unit), candidates) in units.coded.iter().zip(options) {
            let tool = tools[unit.plane];
            let mut pick: Option<(i128, Option<LrUnitType>)> = None;
            for &(kind, delta) in candidates {
                let mut bits = Bits::default();
                for &(symbol, value) in
                    &lr_unit_symbols(tool, unit.plane, kind).map_err(coding("lr unit"))?
                {
                    bits += symbol_cost(self.cdf(cdfs, layout, symbol)?, usize::from(value));
                }
                let value = rd(delta, bits, self.lambda);
                if pick.is_none_or(|(best, _)| value < best) {
                    pick = Some((value, kind));
                }
            }
            let Some((value, kind)) = pick else {
                continue;
            };
            for &(symbol, on) in
                &lr_unit_symbols(tool, unit.plane, kind).map_err(coding("lr unit"))?
            {
                adapt_cdf_u16(self.cdf(cdfs, layout, symbol)?, Symbol::new(u8::from(on)))
                    .map_err(coding("lr CDF"))?;
            }
            cost += value;
            if let Some(kind) = kind {
                lr_on.insert(unit, kind);
            }
        }
        Ok((cost, lr_on))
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
        let mut accumulator = [LumaAccumulator::new()];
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
            .map(|_| LumaAccumulator::new())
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
pub(super) fn units_fit_tiles(core: &FrameHeaderCore, size: u32) -> bool {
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

/// Whether `sse_gain` improves `base_sse` by at least 2%.
pub(super) const fn temporal_sse_enough(sse_gain: u64, base_sse: u64) -> bool {
    base_sse > 0 && (sse_gain as u128) * 50 >= (base_sse as u128)
}

/// Net SSE reduction over luma units selected by a restoration candidate.
#[cold]
#[inline(never)]
fn wiener_ns_sse_gain(
    units: &Units,
    lr_on: &BTreeMap<LrUnit, LrUnitType>,
    pc_delta: &[i64],
    wns_delta: &[i64],
) -> u64 {
    let mut gain = 0i64;
    for (index, &(_, unit)) in units.coded.iter().enumerate() {
        match lr_on.get(&unit) {
            Some(LrUnitType::WienerNs) => gain -= wns_delta[index],
            Some(LrUnitType::PcWiener) if !pc_delta.is_empty() => gain -= pc_delta[index],
            _ => {}
        }
    }
    gain.max(0) as u64
}

/// Whether a temporal luma Wiener-NS bank's `gain` improves luma SSE by `>= 2%`.
#[cold]
#[inline(never)]
fn temporal_luma_enough(units: &Units, off_sse: &[u64], gain: u64) -> bool {
    let off_luma_sse: u64 = units
        .coded
        .iter()
        .zip(off_sse)
        .filter(|((_, unit), _)| unit.plane == 0)
        .map(|(_, &sse)| sse)
        .sum();
    temporal_sse_enough(gain, off_luma_sse)
}

/// Whether a temporal chroma Wiener-NS bank improves `plane` SSE by `>= 2%`.
#[cold]
#[inline(never)]
fn temporal_chroma_enough(
    units: &Units,
    plane: usize,
    lr_on: &BTreeMap<LrUnit, LrUnitType>,
    before: &[u64],
    on: &[u64],
) -> bool {
    let mut gain = 0i64;
    let mut base_sse = 0u64;
    for (index, (_, unit)) in units.coded.iter().enumerate() {
        if unit.plane == plane {
            base_sse += before[index];
            if lr_on.contains_key(unit) {
                gain += before[index] as i64 - on[index] as i64;
            }
        }
    }
    temporal_sse_enough(gain.max(0) as u64, base_sse)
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
