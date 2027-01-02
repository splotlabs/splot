// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-frame film grain slot allocation, reuse and LRU eviction (§ 5.14,
//! § 6.17.10.1, § 7.3.8.8).
//!
//! When [`crate::Config::film_grain_update`] is enabled, each output frame
//! fits a [`FilmGrainModel`] to its unfiltered source and compares it against
//! the up to 8 saved slots (`0..=7`) that are available under the frame's
//! temporal-layer and leading-frame constraints. If the closest eligible slot
//! stays within [`SCALE_REL_RMS_THRESHOLD`] on every plane's effective scaling
//! curve and [`AR_L2_THRESHOLD`] on every plane's normalized AR filter, the
//! frame reuses that `fgm_id` with zero `OBU_FILM_GRAIN` overhead; otherwise
//! it claims an empty slot or evicts the least-recently-used eligible slot and
//! emits one `OBU_FILM_GRAIN` at the frame's temporal layer.

use std::collections::VecDeque;

use crate::headers::{FrameFilmGrain, ObuLayerScope, encode_film_grain_slot_obu};
use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint, MAX_FILM_GRAIN};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::simd::SimdBackend;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};
use splot_recon::PixelFormat;

use super::{
    CHROMA_INDEX, GrainInput, GrainModes, ar, estimate_with_cache, estimate_with_original, merged,
    scaling_at,
};
use crate::config::Config;
use crate::error::{Error, Result, coding};
use crate::gop::{self, GopFrame};
use crate::rate_control::FrameType;

/// Maximum relative RMS difference between two models' effective scaling
/// curves (`scaling / 2^(grain_scaling_minus_8 + grain_scale_shift)`) on any
/// plane for a saved slot to be reused. Chosen at 15% to absorb natural
/// frame-to-frame flat-block estimation jitter (~5-10% on stationary grain)
/// while updating promptly on genuine noise-level or scene changes.
pub(crate) const SCALE_REL_RMS_THRESHOLD: f64 = 0.15;

/// Maximum Euclidean distance between two models' normalized AR filter tap
/// vectors (`coeff / 2^(6 + ar_coeff_shift_minus_6)`, embedded on the
/// canonical lag-3 spatial grid plus the chroma luma tap) on any plane for a
/// saved slot to be reused. Chosen at 0.12 to absorb finite-sample AR jitter
/// (~0.02-0.06) while separating distinct spatial correlation regimes.
pub(crate) const AR_L2_THRESHOLD: f64 = 0.12;

/// Hysteresis multiplier favoring the previously active slot when it still
/// matches within thresholds, preventing frame-to-frame slot ping-ponging.
const LAST_SLOT_HYSTERESIS: f64 = 0.75;

/// Maximum scaling relative RMS and AR L2 change over which a new slot model
/// is smoothly damped toward the previous active slot to prevent grain popping
/// on gradual drifts without delaying genuine scene or regime shifts.
const BLEND_MAX_SCALE_REL_RMS: f64 = 0.26;
/// See [`BLEND_MAX_SCALE_REL_RMS`].
const BLEND_MAX_AR_L2: f64 = 0.18;
/// Weight placed on the newly estimated model during a mild transition blend.
const BLEND_NEW_WEIGHT: f64 = 0.70;

/// 8-bit sample grid used to evaluate effective chroma scaling over `(luma,
/// chroma)` pairs so changes in `(cb/cr_mult, luma_mult, offset)` or
/// `chroma_scaling_from_luma` are compared in the § 7.21.7.5 synthesis domain.
const CHROMA_GRID: [f64; 8] = [16.0, 48.0, 80.0, 112.0, 144.0, 176.0, 208.0, 240.0];

/// Saved state for one § 5.14 film grain model slot (`0..=7`).
#[derive(Debug, Clone)]
struct SlotEntry {
    model: FilmGrainModel,
    mlayer: EmbeddedLayerId,
    tlayer: TemporalLayerId,
    from_leading: bool,
    last_used: u64,
}

/// Manages the 8 § 5.14 film grain model slots across coded output frames for
/// [`crate::Config::film_grain_update`].
#[derive(Clone, Debug, Default)]
pub(crate) struct GrainSlotTable {
    slots: [Option<SlotEntry>; MAX_FILM_GRAIN],
    clock: u64,
    last_slot: Option<u8>,
}

/// The film grain of an output frame, and the `OBU_FILM_GRAIN` in front of it, which can be
/// empty.
type PlannedGrain = (Option<FrameFilmGrain>, Vec<u8>);

/// The film grain of the planned frames of a stream, which depends only on their sources.
#[derive(Clone, Debug)]
pub(crate) struct GrainSession {
    backend: SimdBackend,
    modes: GrainModes,
    xlayer: ExtendedLayerId,
    update: bool,
    /// The model of the last planned key or reset frame; empty when silent.
    key_obu: Option<Vec<u8>>,
    /// Decoded model corresponding to [`Self::key_obu`], used to avoid
    /// re-emitting identical `OBU_FILM_GRAIN` payloads on `intra_only` resets.
    key_model: Option<FilmGrainModel>,
    slots: GrainSlotTable,
    /// The planned frames that are not committed, with their [`GopFrame::frame_index`].
    frames: VecDeque<(u64, PlannedGrain)>,
    /// The planned show-existing frames that are not output.
    shown: VecDeque<PlannedGrain>,
    /// The number of show-existing frames with grain so far, which seeds it.
    shown_count: u64,
    /// Cached flat mid-grey calibration frames.
    cache: ar::CalibrationCache,
}

impl GrainSession {
    /// Initializes film grain state from `config`.
    pub(crate) fn new(config: &Config, backend: SimdBackend) -> Self {
        Self {
            backend,
            modes: GrainModes::from_config(config),
            xlayer: ExtendedLayerId::from_bits(config.extended_layer),
            update: config.film_grain_update,
            key_obu: None,
            key_model: None,
            slots: GrainSlotTable::default(),
            frames: VecDeque::new(),
            shown: VecDeque::new(),
            shown_count: 0,
            cache: ar::CalibrationCache::default(),
        }
    }

    pub(crate) fn estimate(
        &self,
        input: GrainInput<'_>,
        chroma: PixelFormat,
    ) -> Result<Option<FilmGrainModel>> {
        estimate_with_original(self.backend, input, chroma, self.modes)
    }

    /// Whether the last planned key frame has a grain model.
    fn has_model(&self) -> bool {
        self.key_obu.as_ref().is_some_and(|obu| !obu.is_empty())
    }

    /// Plans the grain of the coded frame `plan` from `input`. The frames and the show-existing
    /// frames of a stream are planned in coding order.
    #[cold]
    #[inline(never)]
    pub(crate) fn plan_frame(
        &mut self,
        input: GrainInput<'_>,
        plan: &GopFrame,
        chroma: PixelFormat,
        chroma_idc: ChromaFormatIdc,
    ) -> Result<()> {
        let is_output = plan.show_frame || plan.implicit_output;
        let (fgm_id, obu) = if self.update {
            if plan.is_random_access() {
                self.slots.reset();
            }
            if is_output {
                let layers = (plan.mlayer, plan.tlayer);
                self.select_slot(input, chroma, chroma_idc, layers, plan.leading)?
            } else {
                (None, Vec::new())
            }
        } else {
            let mut emit_reset = false;
            if plan.frame_type == FrameType::Key {
                let model = estimate_with_cache(
                    self.backend,
                    input,
                    chroma,
                    self.modes,
                    Some(&mut self.cache),
                )?;
                let obu = match &model {
                    Some(m) => crate::headers::encode_film_grain_obu(chroma_idc, m, self.xlayer)
                        .map_err(coding("film grain"))?,
                    None => Vec::new(),
                };
                self.key_model = model;
                self.key_obu = Some(obu);
            } else if plan.intra_only {
                let model = estimate_with_cache(
                    self.backend,
                    input,
                    chroma,
                    self.modes,
                    Some(&mut self.cache),
                )?;
                let changed = match (&self.key_model, &model) {
                    (Some(prev), Some(curr)) => model_distance(prev, curr).is_none(),
                    (None, Some(_)) => true,
                    (_, None) => false,
                };
                if model.is_none() {
                    self.key_model = None;
                    self.key_obu = Some(Vec::new());
                } else if changed {
                    let m = model.as_ref().ok_or(Error::Unsupported {
                        what: "missing film grain model",
                    })?;
                    let obu = crate::headers::encode_film_grain_obu(chroma_idc, m, self.xlayer)
                        .map_err(coding("film grain"))?;
                    self.key_model = model;
                    self.key_obu = Some(obu);
                    emit_reset = true;
                }
            }
            let obu = if plan.is_random_access() || emit_reset {
                self.key_obu.clone().ok_or(Error::Unsupported {
                    what: "a random access point without a planned grain model",
                })?
            } else {
                Vec::new()
            };
            ((is_output && self.has_model()).then_some(0), obu)
        };
        let seed = gop::coded_grain_seed(plan.frame_index);
        let grain = fgm_id.map(|id| FrameFilmGrain::new(id, seed));
        self.frames.push_back((plan.frame_index, (grain, obu)));
        Ok(())
    }

    /// Plans the grain of a show-existing frame from `input` at `(tlayer, leading)`.
    #[cold]
    #[inline(never)]
    pub(crate) fn plan_shown(
        &mut self,
        input: GrainInput<'_>,
        chroma: PixelFormat,
        chroma_idc: ChromaFormatIdc,
        tlayer: TemporalLayerId,
        leading: bool,
    ) -> Result<()> {
        let (fgm_id, obu) = if self.update {
            let layers = (EmbeddedLayerId::BASE, tlayer);
            self.select_slot(input, chroma, chroma_idc, layers, leading)?
        } else {
            (self.has_model().then_some(0), Vec::new())
        };
        let grain = fgm_id.map(|id| {
            self.shown_count += 1;
            FrameFilmGrain::new(id, gop::shown_grain_seed(self.shown_count))
        });
        self.shown.push_back((grain, obu));
        Ok(())
    }

    /// The planned grain of the coded frame `plan`.
    #[cold]
    #[inline(never)]
    pub(crate) fn of_frame(&self, plan: &GopFrame) -> Result<(Option<FrameFilmGrain>, &[u8])> {
        let mut frames = self.frames.iter();
        let planned = frames.find(|(index, _)| *index == plan.frame_index);
        let (_, (grain, obu)) = planned.ok_or(Error::Unsupported {
            what: "a frame coded without planned film grain",
        })?;
        Ok((*grain, obu))
    }

    /// Drops the first planned frame, which is committed.
    pub(crate) fn commit(&mut self) {
        self.frames.pop_front();
    }

    /// Takes the planned grain of the next show-existing frame.
    pub(crate) fn take_shown(&mut self) -> Result<PlannedGrain> {
        self.shown.pop_front().ok_or(Error::Unsupported {
            what: "a show-existing frame without planned film grain",
        })
    }

    #[cold]
    #[inline(never)]
    fn select_slot(
        &mut self,
        input: GrainInput<'_>,
        chroma: PixelFormat,
        chroma_idc: ChromaFormatIdc,
        layers: (EmbeddedLayerId, TemporalLayerId),
        leading: bool,
    ) -> Result<(Option<u8>, Vec<u8>)> {
        let Some(model) = estimate_with_cache(
            self.backend,
            input,
            chroma,
            self.modes,
            Some(&mut self.cache),
        )?
        else {
            return Ok((None, Vec::new()));
        };
        let (fgm_id, obu) = self.slots.select(
            model,
            chroma_idc,
            (self.xlayer, layers.0, layers.1),
            leading,
        )?;
        Ok((Some(fgm_id), obu))
    }
}

impl GrainSlotTable {
    /// Clears all tracked slots at a random access point (key or RAS frame,
    /// § 7.3.8.8 / § 7.4.4) so frames at or after the RAP do not depend on
    /// `OBU_FILM_GRAIN` payloads transmitted before it.
    pub(crate) fn reset(&mut self) {
        self.slots = Default::default();
        self.last_slot = None;
    }

    /// Selects an `fgm_id` slot (`0..=7`) for `model` on an output frame in
    /// temporal layer `tlayer` (with `leading` set for leading frames), returning
    /// `(fgm_id, obu_bytes)`. `obu_bytes` is empty when an eligible saved slot is
    /// reused and holds a single `OBU_FILM_GRAIN` at `tlayer` when a slot is
    /// populated or replaced.
    #[cold]
    #[inline(never)]
    pub(crate) fn select(
        &mut self,
        model: FilmGrainModel,
        chroma_idc: ChromaFormatIdc,
        (xlayer, mlayer, tlayer): (ExtendedLayerId, EmbeddedLayerId, TemporalLayerId),
        leading: bool,
    ) -> Result<(u8, Vec<u8>)> {
        self.clock = self.clock.wrapping_add(1);
        let eligible = |entry: &SlotEntry| {
            entry.mlayer.get() <= mlayer.get()
                && entry.tlayer.get() <= tlayer.get()
                && (leading || !entry.from_leading)
        };
        let best = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(slot, entry)| {
                let entry = entry.as_ref()?;
                if !eligible(entry) {
                    return None;
                }
                let distance = model_distance(&model, &entry.model)?;
                let score = if self.last_slot == Some(slot as u8) {
                    distance * LAST_SLOT_HYSTERESIS
                } else {
                    distance
                };
                Some((slot, score))
            })
            .min_by(|&(slot_a, dist_a), &(slot_b, dist_b)| {
                dist_a.total_cmp(&dist_b).then_with(|| slot_a.cmp(&slot_b))
            });
        if let Some((slot, _)) = best {
            if let Some(entry) = self.slots[slot].as_mut() {
                entry.last_used = self.clock;
            }
            self.last_slot = Some(slot as u8);
            return Ok((slot as u8, Vec::new()));
        }
        let model = self
            .last_slot
            .and_then(|slot| self.slots[usize::from(slot)].as_ref())
            .filter(|entry| eligible(entry))
            .and_then(|entry| blend_mild_transition(&entry.model, &model))
            .unwrap_or(model);
        let target = self.pick_slot_to_write((mlayer, tlayer), leading);
        let obu = encode_film_grain_slot_obu(
            chroma_idc,
            target,
            ObuLayerScope {
                xlayer,
                mlayer,
                tlayer,
            },
            &model,
        )
        .map_err(coding("film grain"))?;
        self.slots[usize::from(target)] = Some(SlotEntry {
            model,
            mlayer,
            tlayer,
            from_leading: leading,
            last_used: self.clock,
        });
        self.last_slot = Some(target);
        Ok((target, obu))
    }

    /// Picks the target slot for a new `OBU_FILM_GRAIN` at `(mlayer, tlayer,
    /// leading)`: first an empty slot, then an unreachable leading-frame slot
    /// when coding a regular frame, then the LRU slot at `>= (mlayer, tlayer)`
    /// (preserving lower layers), and finally the overall LRU slot.
    #[cold]
    #[inline(never)]
    fn pick_slot_to_write(
        &self,
        (mlayer, tlayer): (EmbeddedLayerId, TemporalLayerId),
        leading: bool,
    ) -> u8 {
        if let Some(empty) = self.slots.iter().position(Option::is_none) {
            return empty as u8;
        }
        let lru = |predicate: &dyn Fn(&SlotEntry) -> bool| {
            self.slots
                .iter()
                .enumerate()
                .filter_map(|(slot, entry)| {
                    let entry = entry.as_ref()?;
                    predicate(entry).then_some((slot, entry.last_used))
                })
                .min_by_key(|&(slot, used)| (used, slot))
                .map(|(slot, _)| slot as u8)
        };
        if !leading
            && let Some(slot) = lru(&|entry| {
                entry.from_leading
                    && entry.mlayer.get() >= mlayer.get()
                    && entry.tlayer.get() >= tlayer.get()
            })
        {
            return slot;
        }
        if let Some(slot) =
            lru(&|entry| entry.mlayer.get() >= mlayer.get() && entry.tlayer.get() >= tlayer.get())
        {
            return slot;
        }
        lru(&|_| true).unwrap_or(0)
    }
}

/// Blends `curr` toward `prev` in effective scaling and normalized AR space
/// when both share modes, plane activity, chroma indexing, lag and template
/// scale shift and differ moderately within [`BLEND_MAX_SCALE_REL_RMS`] and
/// [`BLEND_MAX_AR_L2`].
fn blend_mild_transition(prev: &FilmGrainModel, curr: &FilmGrainModel) -> Option<FilmGrainModel> {
    if prev.overlap_flag != curr.overlap_flag
        || prev.clip_to_restricted_range != curr.clip_to_restricted_range
        || prev.mc_identity != curr.mc_identity
        || prev.film_grain_block_size != curr.film_grain_block_size
        || prev.chroma_scaling_from_luma != curr.chroma_scaling_from_luma
        || prev.ar_coeff_lag != curr.ar_coeff_lag
        || prev.grain_scale_shift != curr.grain_scale_shift
        || prev.point_y.is_empty() != curr.point_y.is_empty()
        || prev.point_cb.is_empty() != curr.point_cb.is_empty()
        || prev.point_cr.is_empty() != curr.point_cr.is_empty()
        || prev.cb_mult != curr.cb_mult
        || prev.cb_luma_mult != curr.cb_luma_mult
        || prev.cb_offset != curr.cb_offset
        || prev.cr_mult != curr.cr_mult
        || prev.cr_luma_mult != curr.cr_luma_mult
        || prev.cr_offset != curr.cr_offset
    {
        return None;
    }
    let (scale_prev, scale_curr) = (effective_scale(prev), effective_scale(curr));
    let mut max_scale = luma_scale_rel_rms(prev, scale_prev, curr, scale_curr)?;
    for plane in [1usize, 2] {
        max_scale = max_scale.max(chroma_scale_rel_rms(
            prev, scale_prev, curr, scale_curr, plane,
        )?);
    }
    let max_ar = (0..3)
        .map(|plane| ar_l2_distance(prev, curr, plane))
        .fold(0.0f64, f64::max);
    if max_scale > BLEND_MAX_SCALE_REL_RMS || max_ar > BLEND_MAX_AR_L2 {
        return None;
    }
    let w_new = BLEND_NEW_WEIGHT;
    let w_old = 1.0 - w_new;
    let base_shift = f64::from(1u32 << u32::from(curr.grain_scale_shift));
    let blend_points = |old_pts: &[FilmGrainScalingPoint], new_pts: &[FilmGrainScalingPoint]| {
        new_pts
            .iter()
            .map(|p| {
                let old_eff = scaling_at(old_pts, f64::from(p.value)) * scale_prev;
                let new_eff = f64::from(p.scaling) * scale_curr;
                (p.value, (w_new * new_eff + w_old * old_eff) * base_shift)
            })
            .collect::<Vec<_>>()
    };
    let blended = [
        blend_points(&prev.point_y, &curr.point_y),
        blend_points(&prev.point_cb, &curr.point_cb),
        blend_points(&prev.point_cr, &curr.point_cr),
    ];
    let largest = blended
        .iter()
        .flatten()
        .map(|&(_, y)| y)
        .fold(0.0f64, f64::max);
    let scaling_minus_8 = (0..=3u8)
        .rev()
        .find(|&m| largest * f64::from(1u32 << m) <= 255.0)
        .unwrap_or(0);
    let step = f64::from(1u32 << scaling_minus_8);
    let quant_pts = |pts: &[(u32, f64)]| {
        pts.iter()
            .map(|&(v, y)| {
                FilmGrainScalingPoint::new(v, (y * step).round().clamp(0.0, 255.0) as u32)
            })
            .collect::<Vec<_>>()
    };
    let mut out = curr.clone();
    out.grain_scaling_minus_8 = scaling_minus_8;
    out.point_y = quant_pts(&blended[0]);
    out.point_cb = quant_pts(&blended[1]);
    out.point_cr = quant_pts(&blended[2]);

    let div_prev = f64::from(1u32 << (6 + u32::from(prev.ar_coeff_shift_minus_6)));
    let div_curr = f64::from(1u32 << (6 + u32::from(curr.ar_coeff_shift_minus_6)));
    let blend_ar = |old_ar: &[i32], new_ar: &[i32]| {
        if old_ar.len() != new_ar.len() {
            return new_ar
                .iter()
                .map(|&c| f64::from(c) / div_curr)
                .collect::<Vec<_>>();
        }
        old_ar
            .iter()
            .zip(new_ar)
            .map(|(&o, &n)| w_new * f64::from(n) / div_curr + w_old * f64::from(o) / div_prev)
            .collect()
    };
    let ar_f = [
        blend_ar(&prev.ar_coeffs_y, &curr.ar_coeffs_y),
        blend_ar(&prev.ar_coeffs_cb, &curr.ar_coeffs_cb),
        blend_ar(&prev.ar_coeffs_cr, &curr.ar_coeffs_cr),
    ];
    let max_tap = ar_f.iter().flatten().fold(0.0f64, |m, &c| m.max(c.abs()));
    let shift = (6..=9u8)
        .rev()
        .find(|&s| max_tap * f64::from(1u32 << s) <= 127.0)
        .unwrap_or(6);
    out.ar_coeff_shift_minus_6 = shift - 6;
    let ar_scale = f64::from(1u32 << shift);
    let quant_ar = |v: &[f64]| {
        v.iter()
            .map(|&c| (c * ar_scale).round().clamp(-128.0, 127.0) as i32)
            .collect::<Vec<_>>()
    };
    out.ar_coeffs_y = quant_ar(&ar_f[0]);
    out.ar_coeffs_cb = quant_ar(&ar_f[1]);
    out.ar_coeffs_cr = quant_ar(&ar_f[2]);
    Some(out)
}

/// Normalized distance in `0.0..=1.0` when `a` and `b` match within
/// [`SCALE_REL_RMS_THRESHOLD`] and [`AR_L2_THRESHOLD`], or `None` when they
/// differ beyond threshold or have incompatible synthesis modes / plane
/// activity.
#[cold]
#[inline(never)]
pub(crate) fn model_distance(a: &FilmGrainModel, b: &FilmGrainModel) -> Option<f64> {
    if a.overlap_flag != b.overlap_flag
        || a.clip_to_restricted_range != b.clip_to_restricted_range
        || a.mc_identity != b.mc_identity
        || a.film_grain_block_size != b.film_grain_block_size
    {
        return None;
    }
    let scale_a = effective_scale(a);
    let scale_b = effective_scale(b);
    let mut max_scale = 0.0f64;
    let mut max_ar = 0.0f64;

    let luma_scale = luma_scale_rel_rms(a, scale_a, b, scale_b)?;
    max_scale = max_scale.max(luma_scale);
    for plane in [1usize, 2] {
        let chroma_scale = chroma_scale_rel_rms(a, scale_a, b, scale_b, plane)?;
        max_scale = max_scale.max(chroma_scale);
    }
    if max_scale > SCALE_REL_RMS_THRESHOLD {
        return None;
    }
    for plane in 0..3 {
        let ar_dist = ar_l2_distance(a, b, plane);
        max_ar = max_ar.max(ar_dist);
    }
    if max_ar > AR_L2_THRESHOLD {
        return None;
    }
    Some((max_scale / SCALE_REL_RMS_THRESHOLD).max(max_ar / AR_L2_THRESHOLD))
}

/// Physical scaling multiplier `2^-(grain_scaling_minus_8 + grain_scale_shift)`
/// of a § 7.21.7.5 scaling curve.
fn effective_scale(model: &FilmGrainModel) -> f64 {
    let shift = u32::from(model.grain_scaling_minus_8) + u32::from(model.grain_scale_shift);
    1.0 / f64::from(1u32 << shift)
}

/// Relative RMS difference between two luma effective scaling curves over
/// `0..=255`; `None` if one plane is active and the other is silent.
fn luma_scale_rel_rms(
    a: &FilmGrainModel,
    scale_a: f64,
    b: &FilmGrainModel,
    scale_b: f64,
) -> Option<f64> {
    let pairs = (0..=255u16).map(|x| {
        let x = f64::from(x);
        (
            scaling_at(&a.point_y, x) * scale_a,
            scaling_at(&b.point_y, x) * scale_b,
        )
    });
    rel_rms(pairs)
}

/// Relative RMS difference between two chroma effective scaling surfaces on
/// [`CHROMA_GRID`] x [`CHROMA_GRID`]; `None` if one plane is active and the
/// other is silent.
fn chroma_scale_rel_rms(
    a: &FilmGrainModel,
    scale_a: f64,
    b: &FilmGrainModel,
    scale_b: f64,
    plane: usize,
) -> Option<f64> {
    let eval = |model: &FilmGrainModel, scale: f64, luma: f64, chroma: f64| {
        if model.chroma_scaling_from_luma {
            return scaling_at(&model.point_y, luma) * scale;
        }
        let (points, mult, luma_mult, offset) = if plane == 1 {
            (
                &model.point_cb,
                model.cb_mult,
                model.cb_luma_mult,
                model.cb_offset,
            )
        } else {
            (
                &model.point_cr,
                model.cr_mult,
                model.cr_luma_mult,
                model.cr_offset,
            )
        };
        if points.is_empty() {
            return 0.0;
        }
        let index = (
            mult.unwrap_or(CHROMA_INDEX.0),
            luma_mult.unwrap_or(CHROMA_INDEX.1),
            offset.unwrap_or(CHROMA_INDEX.2),
        );
        scaling_at(points, merged(index, luma, chroma).clamp(0.0, 255.0)) * scale
    };
    let pairs = CHROMA_GRID.iter().flat_map(|&luma| {
        CHROMA_GRID.iter().map(move |&chroma| {
            (
                eval(a, scale_a, luma, chroma),
                eval(b, scale_b, luma, chroma),
            )
        })
    });
    rel_rms(pairs)
}

/// `sqrt(sum((a - b)^2)) / max(sqrt(sum(a^2)), sqrt(sum(b^2)))`, returning
/// `Some(0.0)` when both signals are identically zero and `None` when exactly
/// one signal is zero.
fn rel_rms(pairs: impl Iterator<Item = (f64, f64)>) -> Option<f64> {
    let (mut diff_sq, mut a_sq, mut b_sq) = (0.0, 0.0, 0.0);
    for (a, b) in pairs {
        let d = a - b;
        diff_sq += d * d;
        a_sq += a * a;
        b_sq += b * b;
    }
    let denom = a_sq.max(b_sq);
    if denom == 0.0 {
        return Some(0.0);
    }
    if a_sq == 0.0 || b_sq == 0.0 {
        return None;
    }
    Some((diff_sq / denom).sqrt())
}

/// Euclidean distance between two models' normalized AR coefficients on
/// `plane`, aligned on the canonical lag-3 spatial offset grid plus the
/// chroma luma tap.
fn ar_l2_distance(a: &FilmGrainModel, b: &FilmGrainModel, plane: usize) -> f64 {
    let va = ar_vector(a, plane);
    let vb = ar_vector(b, plane);
    va.iter()
        .zip(&vb)
        .map(|(x, y)| {
            let d = x - y;
            d * d
        })
        .sum::<f64>()
        .sqrt()
}

/// Embeds `model`'s AR taps for `plane` into the canonical lag-3 spatial grid
/// plus the chroma luma tap at index [`ar::TAPS`], scaled by
/// `2^-(6 + ar_coeff_shift_minus_6)`.
fn ar_vector(model: &FilmGrainModel, plane: usize) -> [f64; ar::TAPS + 1] {
    let mut out = [0.0; ar::TAPS + 1];
    let coeffs = match plane {
        0 => &model.ar_coeffs_y,
        1 => &model.ar_coeffs_cb,
        _ => &model.ar_coeffs_cr,
    };
    if coeffs.is_empty() {
        return out;
    }
    let luma_tap = plane > 0 && model.num_y_points > 0;
    let set = ar::tap_set(usize::from(model.ar_coeff_lag), luma_tap);
    let divisor = f64::from(1u32 << (6 + u32::from(model.ar_coeff_shift_minus_6)));
    for (&index, &coeff) in set.iter().zip(coeffs) {
        out[index] = f64::from(coeff) / divisor;
    }
    out
}
