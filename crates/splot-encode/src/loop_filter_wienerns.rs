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
use std::ops::Range;

#[cfg(test)]
use crate::encoder_syntax::apply_loop_filters;
use crate::encoder_syntax::{
    LrLayout, LrSourceBlock, LrSymbol, LrUnit, LrUnitType, PcWienerClassMap, RestorationSources,
    WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_Y_PAIRS, apply_loop_restoration, pc_wiener_cell_classes,
};
use crate::headers::{FrameFilterParams, FrameWienerNs};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::DECODE_NUM_FILTER_CLASSES;
use splot_core::headers::frame::{FrameHeaderCore, FrameRestorationType, WienerNsFrameFilterBank};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::simd::SimdBackend;
use splot_core::symbol::Symbol;
use splot_parallel::WorkerPool;
use splot_recon::{
    DecodedFrame, DecodedFrameInfo, LoopRestorationPlaneBounds, LoopRestorationSource,
    LoopRestorationSourceBounds, PC_WIENER_LUT_CLASSES, PixelFormat, PlaneId,
    WienerNsChromaLumaWindow, WienerNsChromaScratch, wiener_ns_chroma_luma_window_with,
};

use super::ccso::rd;
use super::{Search, coding};
use crate::error::{Error, Result};
use crate::frame::SourceFrame;
use crate::intra_frame::map_tiles;
use crate::kernels::wiener::{WienerAccumulator, WienerClassAccumulator, WienerStats};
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
/// Rows and columns the luma and the chroma taps reach.
const LUMA_RADIUS: usize = 4;
const CHROMA_RADIUS: usize = 2;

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

/// The two frames § 7.20.2 reads: `curr` (`CurrFrame`, the deblocked frame)
/// past the stripe of a block and `cdef` (`CdefFrame`, the CDEF and CCSO
/// output) inside it.
#[derive(Clone, Copy)]
struct Sources<'a> {
    curr: &'a DecodedFrame<u16>,
    cdef: &'a DecodedFrame<u16>,
}

/// What the normal equations of a frame's units read: the source picture,
/// the § 7.20.2 source frames, the worker pool and `cfl_ds_filter_index`.
#[derive(Clone, Copy)]
struct StatsInput<'a> {
    source: &'a SourceFrame,
    sources: Sources<'a>,
    pool: Option<&'a WorkerPool>,
    cfl: u8,
}

/// Source samples around one block at `(x0, y0)` of its plane, `radius`
/// samples past it on every side, row after row.
#[derive(Clone, Copy)]
struct Window<'a> {
    samples: &'a [u16],
    width: usize,
    radius: usize,
    x0: usize,
    y0: usize,
}

impl<'a> Window<'a> {
    /// The § 7.20.2 source samples of `plane` around `block`, kept in `buffer`.
    fn source(
        buffer: &'a mut Vec<u16>,
        sources: Sources<'_>,
        (plane, block): (PlaneId, &LrSourceBlock),
        radius: usize,
    ) -> Result<Self> {
        let rect = block.rect;
        source_window(
            sources,
            (plane, &block.bounds),
            (rect.x(), rect.y(), rect.width(), rect.height()),
            (radius, radius),
            buffer,
        )?;
        Ok(Self {
            samples: buffer,
            width: rect.width() + 2 * radius,
            radius,
            x0: rect.x(),
            y0: rect.y(),
        })
    }

    /// Row `y + dy` of the plane from column `x0 - radius`.
    fn row(&self, y: usize, dy: isize) -> &'a [u16] {
        let start = ((y - self.y0 + self.radius) as isize + dy) as usize * self.width;
        &self.samples[start..start + self.width]
    }

    /// `source - m` over the columns `span` of row `y`, `source` from column `0`.
    fn target(&self, y: usize, span: Range<usize>, source: &[u16], out: &mut Vec<i32>) {
        let centre = &self.row(y, 0)[self.radius..];
        let local = span.start - self.x0..span.end - self.x0;
        crate::kernels::wiener::differences(&source[span], &centre[local], out);
    }

    /// The pair feature `s(dy, dx) + s(-dy, -dx) - 2m` over `span` of row `y`.
    fn pair(&self, y: usize, span: Range<usize>, (dy, dx): (isize, isize), out: &mut Vec<i32>) {
        let radius = self.radius as isize;
        let (plus, minus, centre) = (self.row(y, dy), self.row(y, -dy), self.row(y, 0));
        let (ahead, behind) = ((radius + dx) as usize, (radius - dx) as usize);
        let (start, len) = (span.start - self.x0, span.len());
        crate::kernels::wiener::pair_features(
            &plus[start + ahead..][..len],
            &minus[start + behind..][..len],
            &centre[start + self.radius..][..len],
            out,
        );
    }

    /// The tap difference `s(dy, dx) - m` over `span` of row `y`.
    fn diff(&self, y: usize, span: Range<usize>, (dy, dx): (isize, isize), out: &mut Vec<i32>) {
        let (tap, centre) = (self.row(y, dy), self.row(y, 0));
        let (p, c) = ((self.radius as isize + dx) as usize, self.radius);
        let (start, len) = (span.start - self.x0, span.len());
        crate::kernels::wiener::differences(
            &tap[start + p..][..len],
            &centre[start + c..][..len],
            out,
        );
    }
}

impl Search<'_> {
    /// Luma loop restoration of `pc` (PC-Wiener or Wiener-NS at `pc`'s luma
    /// unit size), whichever costs least, over the precomputed CDEF/CCSO
    /// output `off`; restoration off returns no units. Each candidate runs the
    /// decoder's restoration alone on `off` while reading the two rows past
    /// each stripe from `pre_cdef` (§ 7.20.2).
    #[inline(never)]
    pub(super) fn restoration_luma_rd(
        &self,
        pc: &FrameFilterParams,
        (preset, pre_cdef, off): (
            &PresetParams,
            Option<&DecodedFrame<u16>>,
            &DecodedFrame<u16>,
        ),
        pc_classes: &mut Option<PcWienerClassMap>,
    ) -> Result<Choice> {
        let filter = self.seq.filter.ok_or(Error::Unsupported {
            what: "a sequence header without filter config",
        })?;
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
        let units = Units::new(self.seq, &core, off.info())?;
        let input = self.stats_input(Sources {
            curr: pre_cdef.unwrap_or(off),
            cdef: off,
        });
        let off_bits = self
            .header(&FrameFilterParams {
                lr_luma_unit_size: None,
                ..*pc
            })?
            .consumed_bits;
        let off_sse = self.unit_sse(off, &units, None);
        let deltas = |params: &FrameFilterParams, units: &Units, plane, kind| -> Result<Vec<i64>> {
            let frame = self.restored(params, input.sources, &units.all(plane, kind))?;
            let sse = self.unit_sse(&frame, units, Some(plane));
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
                        *pc_classes = Some(
                            pc_wiener_cell_classes(
                                self.seq,
                                &core,
                                self.recorder,
                                (input.sources.curr, input.sources.cdef),
                            )
                            .map_err(coding("PC-Wiener classes"))?,
                        );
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
        (preset, pre_cdef, off): (
            &PresetParams,
            Option<&DecodedFrame<u16>>,
            &DecodedFrame<u16>,
        ),
        base_luma_unit: u32,
    ) -> Result<Choice> {
        let filter = self.seq.filter.ok_or(Error::Unsupported {
            what: "a sequence header without filter config",
        })?;
        if preset.wiener_ns_chroma == 0
            || filter.lr_uv_wiener_nonsep_disabled
            || off.plane(PlaneId::U).is_none()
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
        let input = self.stats_input(Sources {
            curr: pre_cdef.unwrap_or(off),
            cdef: off,
        });
        let off_bits = self
            .header(&FrameFilterParams {
                lr_luma_unit_size: None,
                lr_luma_wiener_ns: None,
                lr_chroma_unit_size: None,
                lr_chroma_wiener_ns: [None; 2],
                ..best.params
            })?
            .consumed_bits;
        let format = off.info().pixel_format();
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
        let off = input.sources.cdef;
        let format = off.info().pixel_format();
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
        let probe_units = Units::new(self.seq, &self.header(&probe)?, off.info())?;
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
        let base_units = Units::new(self.seq, &self.header(&base_params)?, off.info())?;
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
                let units = Units::new(self.seq, &core, off.info())?;
                let frame = self.restored(
                    &params,
                    input.sources,
                    &units.all(plane, LrUnitType::WienerNs),
                )?;
                let on = self.unit_sse(&frame, &units, Some(plane));
                let before = before.get_or_insert_with(|| self.unit_sse(off, &units, Some(plane)));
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

    /// `sources.cdef` restored alone by the decoder with the restoration of
    /// `params` on the units of `lr_on`, reading § 7.20.2
    /// (`docs/spec/av2/1.0.0/07-decoding-process.md`) stripe borders from
    /// `sources.curr`.
    fn restored(
        &self,
        params: &FrameFilterParams,
        sources: Sources<'_>,
        lr_on: &[(LrUnit, LrUnitType)],
    ) -> Result<DecodedFrame<u16>> {
        let core = self.header(params)?;
        apply_loop_restoration(
            self.seq,
            &core,
            self.recorder,
            RestorationSources {
                deblocked: sources.curr,
                filtered: sources.cdef,
            },
            lr_on,
        )
        .map_err(coding("loop restoration"))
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

    /// The units' squared error in `frame`, in [`Units`] order (only units on
    /// `plane_only` when given, `0` for others).
    fn unit_sse(
        &self,
        frame: &DecodedFrame<u16>,
        units: &Units,
        plane_only: Option<usize>,
    ) -> Vec<u64> {
        units
            .coded
            .iter()
            .zip(&units.blocks)
            .map(|(&(_, unit), blocks)| {
                if plane_only.is_some_and(|plane| unit.plane != plane) {
                    return 0;
                }
                blocks
                    .iter()
                    .map(|block| {
                        let r = block.rect;
                        self.sse(frame, unit.plane, (r.x(), r.y(), r.width(), r.height()))
                    })
                    .sum()
            })
            .collect()
    }

    /// The [`StatsInput`] of the frame with source frames `sources`.
    fn stats_input<'a>(&'a self, sources: Sources<'a>) -> StatsInput<'a> {
        StatsInput {
            source: self.source,
            sources,
            pool: self.pool,
            cfl: self
                .seq
                .intra
                .as_ref()
                .map_or(0, |intra| intra.cfl_ds_filter_index),
        }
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
fn luma_stats(input: StatsInput<'_>, units: &Units) -> Result<Vec<WienerStats>> {
    let max = u64::from(input.sources.cdef.bit_depth().max_sample());
    let source_size = input.source.plane_sizes()[0];
    let source = &input.source.planes()[0];
    map_tiles(input.pool, units.of_plane(0), |index| {
        let mut stats = WienerStats::new(LUMA_COEFFS);
        let mut lanes = WienerAccumulator::<LUMA_COEFFS>::new(4 * max * max);
        let mut features: [Vec<i32>; LUMA_COEFFS] = Default::default();
        let (mut target, mut buffer) = (Vec::new(), Vec::new());
        for block in &units.blocks[index] {
            let window =
                Window::source(&mut buffer, input.sources, (PlaneId::Y, block), LUMA_RADIUS)?;
            for (y, span) in block_rows(block, source_size) {
                let row = &source[y * source_size.width()..];
                luma_row(&window, y, span, row, (&mut features, &mut target));
                let rows = core::array::from_fn(|k| features[k].as_slice());
                lanes.add(&rows, &target, &mut stats);
            }
        }
        lanes.flush(&mut stats);
        Ok(stats)
    })
}

/// The normal equations of each U and each V unit, in [`Units`] order of
/// the plane's units, on its visible samples, from the § 7.20.2 source
/// samples and the § 7.20.3 luma samples of its positions, which a U unit
/// and the V unit of the same position share.
fn chroma_stats(
    input: StatsInput<'_>,
    units: &Units,
    planes_mask: [bool; 2],
) -> Result<[Vec<WienerStats>; 2]> {
    let cdef = input.sources.cdef;
    let format = cdef.info().pixel_format();
    let max = u64::from(cdef.bit_depth().max_sample());
    let (sizes, planes) = (input.source.plane_sizes(), input.source.planes());
    let backend = crate::simd_backend().ok_or(Error::Unsupported {
        what: "SIMD backend",
    })?;
    let mismatch = || Error::Unsupported {
        what: "U and V restoration units of different geometry",
    };
    let (u, v) = (units.of_plane(1), units.of_plane(2));
    if u.len() != v.len() {
        return Err(mismatch());
    }
    let jobs: Vec<_> = u.into_iter().zip(v).collect();
    let pairs = map_tiles(input.pool, jobs, |(u, v)| {
        let (u_unit, v_unit) = (units.coded[u].1, units.coded[v].1);
        if (u_unit.tile, u_unit.row, u_unit.col) != (v_unit.tile, v_unit.row, v_unit.col)
            || units.blocks[u] != units.blocks[v]
        {
            return Err(mismatch());
        }
        let mut stats = [
            WienerStats::new(CHROMA_COEFFS),
            WienerStats::new(CHROMA_COEFFS),
        ];
        let mut lanes: Vec<_> = (0..2)
            .map(|_| WienerAccumulator::<CHROMA_COEFFS>::new(4 * max * max))
            .collect();
        let mut features: [Vec<i32>; CHROMA_COEFFS] = Default::default();
        let mut target = Vec::new();
        let mut buffers: [Vec<u16>; 3] = Default::default();
        let mut scratch = WienerNsChromaScratch::default();
        for block in &units.blocks[u] {
            let [luma_buffer, u_buffer, v_buffer] = &mut buffers;
            let chroma = [
                Window::source(u_buffer, input.sources, (PlaneId::U, block), CHROMA_RADIUS)?,
                Window::source(v_buffer, input.sources, (PlaneId::V, block), CHROMA_RADIUS)?,
            ];
            let luma = chroma_luma((backend, input, format), block, (luma_buffer, &mut scratch))?;
            for (plane, window) in chroma.iter().enumerate() {
                if !planes_mask[plane] {
                    continue;
                }
                let size = sizes[plane + 1];
                for (y, span) in block_rows(block, size) {
                    let row = &planes[plane + 1][y * size.width()..];
                    window.target(y, span.clone(), row, &mut target);
                    for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
                        if k % 2 == 0 {
                            window.pair(y, span.clone(), (dy, dx), &mut features[k / 2]);
                        }
                        luma.diff(y, span.clone(), (dy, dx), &mut features[CHROMA_SHORT + k]);
                    }
                    let rows = core::array::from_fn(|k| features[k].as_slice());
                    lanes[plane].add(&rows, &target, &mut stats[plane]);
                }
            }
        }
        for (lanes, stats) in lanes.iter_mut().zip(&mut stats) {
            lanes.flush(stats);
        }
        Ok(stats)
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
    input: StatsInput<'_>,
    units: &Units,
    class: &(dyn Fn(usize, usize) -> Option<u8> + Sync),
    taken: Option<&[bool]>,
    keep_units: bool,
) -> Result<(Vec<WienerStats>, Vec<WienerStats>, UnitClassStats)> {
    let unclassified = || Error::Unsupported {
        what: "a luma sample without a PC-Wiener class",
    };
    let max = u64::from(input.sources.cdef.bit_depth().max_sample());
    let source_size = input.source.plane_sizes()[0];
    let source = &input.source.planes()[0];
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
    let jobs = map_tiles(input.pool, rows, |row| {
        let mut lanes =
            WienerClassAccumulator::<LUMA_COEFFS>::new(PC_WIENER_LUT_CLASSES, 4 * max * max);
        let mut unit_classes = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
        let mut totals = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
        let mut singles = Vec::with_capacity(row.len());
        let mut kept_units = Vec::with_capacity(if keep_units { row.len() } else { 0 });
        let mut features: [Vec<i32>; LUMA_COEFFS] = Default::default();
        let (mut target, mut cells, mut buffer) = (Vec::new(), Vec::new(), Vec::new());
        for (index, coded) in row {
            for block in &units.blocks[coded] {
                let window =
                    Window::source(&mut buffer, input.sources, (PlaneId::Y, block), LUMA_RADIUS)?;
                for (y, span) in block_rows(block, source_size) {
                    cells.clear();
                    for x in span.clone().step_by(4) {
                        cells.push(class(x, y).ok_or_else(unclassified)?);
                    }
                    let line = &source[y * source_size.width()..];
                    luma_row(&window, y, span, line, (&mut features, &mut target));
                    let rows = core::array::from_fn(|k| features[k].as_slice());
                    lanes.add(&rows, &target, &cells, &mut unit_classes);
                }
            }
            let mut single = WienerStats::new(LUMA_COEFFS);
            let mut unit_kept = Vec::new();
            for class in lanes.flush(&mut unit_classes) {
                let stats =
                    core::mem::replace(&mut unit_classes[class], WienerStats::new(LUMA_COEFFS));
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

/// The luma features and target of the samples `span` of row `y`.
fn luma_row(
    padded: &Window<'_>,
    y: usize,
    span: Range<usize>,
    source: &[u16],
    (features, target): (&mut [Vec<i32>; LUMA_COEFFS], &mut Vec<i32>),
) {
    padded.target(y, span.clone(), source, target);
    for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_Y_PAIRS.iter().enumerate() {
        padded.pair(y, span.clone(), (dy, dx), &mut features[k]);
    }
}

/// The visible rows of `block` and their column spans.
fn block_rows(
    block: &LrSourceBlock,
    size: splot_recon::PlaneSize,
) -> impl Iterator<Item = (usize, Range<usize>)> {
    let rect = block.rect;
    let columns = rect.x()..(rect.x() + rect.width()).min(size.width());
    (rect.y()..(rect.y() + rect.height()).min(size.height())).map(move |y| (y, columns.clone()))
}

/// Writes to `out` the § 7.20.2 source rows of `plane` with `bounds` over
/// the `width x height` samples at `(x, y)` of the plane and `(radius_x,
/// radius_y)` samples past them on each side, row after row: the row of each
/// position from the frame § 7.20.2 selects, its columns clipped to
/// `LumaStartX..=LumaEndX`.
fn source_window(
    sources: Sources<'_>,
    (plane, bounds): (PlaneId, &LoopRestorationSourceBounds),
    (x, y, width, height): (usize, usize, usize, usize),
    (radius_x, radius_y): (usize, usize),
    out: &mut Vec<u16>,
) -> Result<()> {
    let outside = || Error::Unsupported {
        what: "a restoration source row outside the frame",
    };
    let resolved =
        LoopRestorationPlaneBounds::new(plane, bounds).map_err(coding("restoration source"))?;
    let (left, right) = (
        resolved.sample(isize::MIN, 0).x,
        resolved.sample(isize::MAX, 0).x,
    );
    let row_len = width + 2 * radius_x;
    let start = x as isize - radius_x as isize;
    let pre = (left as isize - start).clamp(0, row_len as isize) as usize;
    let first = start + pre as isize;
    let mid = ((start + row_len as isize).min(right as isize + 1) - first).max(0) as usize;
    let post = row_len - pre - mid;
    let (curr, cdef) = (
        sources.curr.plane(plane).ok_or_else(outside)?,
        sources.cdef.plane(plane).ok_or_else(outside)?,
    );
    out.clear();
    out.reserve(row_len * (height + 2 * radius_y));
    for k in 0..height + 2 * radius_y {
        let at = resolved.sample(0, (y + k) as isize - radius_y as isize);
        let frame = match at.source {
            LoopRestorationSource::CurrFrame => curr,
            LoopRestorationSource::CdefFrame => cdef,
        };
        let row = frame
            .samples()
            .get(at.y * frame.stride_samples()..)
            .and_then(|row| row.get(..=right))
            .ok_or_else(outside)?;
        let middle = row
            .get(first as usize..first as usize + mid)
            .ok_or_else(outside)?;
        out.extend(core::iter::repeat_n(row[left], pre));
        out.extend_from_slice(middle);
        out.extend(core::iter::repeat_n(row[right], post));
    }
    Ok(())
}

/// The § 7.20.3 `get_luma_sample` values around the chroma `block`, as a
/// [`Window`] of the shape of its chroma source samples; the luma source rows
/// go to `buffer` and the values stay in `scratch`.
fn chroma_luma<'s>(
    (backend, input, format): (SimdBackend, StatsInput<'_>, PixelFormat),
    block: &LrSourceBlock,
    (buffer, scratch): (&mut Vec<u16>, &'s mut WienerNsChromaScratch),
) -> Result<Window<'s>> {
    let (sub_x, sub_y) = (format.subsampling_x(), format.subsampling_y());
    let rect = block.rect;
    let luma_width = (rect.width() + 2 * CHROMA_RADIUS) << sub_x;
    source_window(
        input.sources,
        (PlaneId::Y, &block.bounds),
        (
            rect.x() << sub_x,
            rect.y() << sub_y,
            rect.width() << sub_x,
            rect.height() << sub_y,
        ),
        (CHROMA_RADIUS << sub_x, CHROMA_RADIUS << sub_y),
        buffer,
    )?;
    let luma_rows: Vec<&[u16]> = buffer.chunks_exact(luma_width).collect();
    let cdef = input.sources.cdef;
    let window = WienerNsChromaLumaWindow {
        x: rect.x(),
        y: rect.y(),
        width: rect.width(),
        height: rect.height(),
        bit_depth: cdef.bit_depth(),
        subsampling_x: sub_x,
        subsampling_y: sub_y,
        luma_start_x: block.bounds.luma_start_x,
        luma_end_x: block.bounds.luma_end_x,
        mi_rows: cdef.info().storage_luma_size().height().div_ceil(4),
        cfl_ds_filter_index: input.cfl,
    };
    let samples = wiener_ns_chroma_luma_window_with(
        backend,
        crate::kernel_selection(),
        &window,
        &luma_rows,
        scratch,
    )
    .map_err(coding("restoration luma"))?;
    Ok(Window {
        samples,
        width: rect.width() + 2 * CHROMA_RADIUS,
        radius: CHROMA_RADIUS,
        x0: rect.x(),
        y0: rect.y(),
    })
}

#[path = "loop_filter_wienerns_fit.rs"]
mod fit;
use fit::one_class_bank;

#[cfg(test)]
#[path = "loop_filter_wienerns_tests.rs"]
mod tests;
