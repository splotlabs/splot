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

use splot_core::headers::film_grain::{FilmGrainModel, MAX_FILM_GRAIN};
use splot_core::headers::frame::{FrameFilmGrain, ObuLayerScope, encode_film_grain_slot_obu};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};
use splot_recon::PixelFormat;

use super::{
    CHROMA_INDEX, GrainModes, ar, estimate_obu, estimate_obu_with_original, estimate_with_original,
    merged, scaling_at,
};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::frame::SourceFrame;
use crate::gop::{self, GopFrame, SwitchKind};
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
#[derive(Debug, Default)]
pub(crate) struct GrainSlotTable {
    slots: [Option<SlotEntry>; MAX_FILM_GRAIN],
    clock: u64,
}

/// Per-stream film grain estimation and wave-preparation state owned by
/// [`crate::intra_frame::IntraFrameCoder`].
#[derive(Debug)]
pub(crate) struct GrainSession {
    modes: GrainModes,
    xlayer: ExtendedLayerId,
    update: bool,
    active: bool,
    prepared_key: Option<(bool, Vec<u8>)>,
    slots: GrainSlotTable,
    wave_frames: Vec<(u64, Option<u8>, Vec<u8>)>,
    wave_sefs: VecDeque<(Option<u8>, Vec<u8>)>,
}

impl GrainSession {
    /// Initializes film grain state from `config`.
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            modes: GrainModes::from_config(config),
            xlayer: ExtendedLayerId::from_bits(config.extended_layer),
            update: config.film_grain_update,
            active: false,
            prepared_key: None,
            slots: GrainSlotTable::default(),
            wave_frames: Vec::new(),
            wave_sefs: VecDeque::new(),
        }
    }

    /// The synthesis modes derived from [`Config`].
    pub(crate) const fn modes(&self) -> GrainModes {
        self.modes
    }

    /// Clears prepared per-wave decisions before preparing the next wave.
    pub(crate) fn start_wave(&mut self) {
        self.wave_frames.clear();
        self.wave_sefs.clear();
    }

    /// Records whether the last committed key frame emitted a grain model
    /// (used when per-frame slot updates are off).
    pub(crate) fn commit_key(&mut self, active: bool) {
        self.active = active;
        self.prepared_key = None;
    }

    /// Prepares film grain state for coded frame `plan` from its unfiltered
    /// `source` (and pre-denoise `original` when denoising is active) before
    /// its wave runs.
    #[cold]
    #[inline(never)]
    pub(crate) fn prepare_frame(
        &mut self,
        source: &SourceFrame,
        original: Option<&SourceFrame>,
        plan: &GopFrame,
        chroma: PixelFormat,
        chroma_idc: ChromaFormatIdc,
    ) -> Result<()> {
        if !self.update {
            if plan.frame_type == FrameType::Key {
                self.prepared_key = Some(estimate_obu_with_original(
                    source,
                    original,
                    chroma,
                    chroma_idc,
                    self.modes,
                    self.xlayer,
                )?);
            }
            return Ok(());
        }
        if plan.frame_type == FrameType::Key || plan.switch == Some(SwitchKind::Ras) {
            self.slots.reset();
        }
        if !(plan.show_frame || plan.implicit_output) {
            return Ok(());
        }
        let (fgm_id, obu) = self.select_slot(
            source,
            original,
            chroma,
            chroma_idc,
            (plan.mlayer, plan.tlayer),
            plan.leading,
        )?;
        self.wave_frames.push((plan.frame_index, fgm_id, obu));
        Ok(())
    }

    /// Prepares film grain state for a show-existing output frame from its
    /// unfiltered `source` (and pre-denoise `original` when denoising is
    /// active) at `(tlayer, leading)`, in bitstream order.
    #[cold]
    #[inline(never)]
    pub(crate) fn prepare_sef(
        &mut self,
        source: &SourceFrame,
        original: Option<&SourceFrame>,
        chroma: PixelFormat,
        chroma_idc: ChromaFormatIdc,
        tlayer: TemporalLayerId,
        leading: bool,
    ) -> Result<()> {
        if !self.update {
            return Ok(());
        }
        let prepared = self.select_slot(
            source,
            original,
            chroma,
            chroma_idc,
            (EmbeddedLayerId::BASE, tlayer),
            leading,
        )?;
        self.wave_sefs.push_back(prepared);
        Ok(())
    }

    /// Returns `(film_grain_config, obu_bytes)` for coded frame `plan`.
    #[cold]
    #[inline(never)]
    pub(crate) fn frame_grain(
        &self,
        source: &SourceFrame,
        plan: &GopFrame,
        chroma: PixelFormat,
        chroma_idc: ChromaFormatIdc,
    ) -> Result<(Option<FrameFilmGrain>, Vec<u8>)> {
        if self.update {
            if !(plan.show_frame || plan.implicit_output) {
                return Ok((None, Vec::new()));
            }
            let Some((_, fgm_id, obu)) = self
                .wave_frames
                .iter()
                .find(|(index, _, _)| *index == plan.frame_index)
            else {
                return Err(Error::Unsupported {
                    what: "a frame coded without prepared film grain update state",
                });
            };
            let grain =
                fgm_id.map(|id| FrameFilmGrain::new(id, gop::coded_grain_seed(plan.frame_index)));
            return Ok((grain, obu.clone()));
        }
        let (grain_on, obu) = if plan.frame_type == FrameType::Key {
            match &self.prepared_key {
                Some(prepared) => prepared.clone(),
                None => estimate_obu(source, chroma, chroma_idc, self.modes, self.xlayer)?,
            }
        } else {
            (self.active, Vec::new())
        };
        let grain = (grain_on && (plan.show_frame || plan.implicit_output))
            .then(|| FrameFilmGrain::new(0, gop::coded_grain_seed(plan.frame_index)));
        Ok((grain, obu))
    }

    /// Pops `(film_grain_config, obu_bytes)` for the next show-existing frame.
    pub(crate) fn pop_sef_grain(
        &mut self,
        enabled: bool,
        shown_existing: &mut u64,
    ) -> Result<(Option<FrameFilmGrain>, Vec<u8>)> {
        if self.update && enabled {
            let (fgm_id, obu) = self.wave_sefs.pop_front().ok_or(Error::Unsupported {
                what: "a show-existing frame without prepared film grain update state",
            })?;
            let grain = fgm_id.map(|id| {
                *shown_existing += 1;
                FrameFilmGrain::new(id, gop::shown_grain_seed(*shown_existing))
            });
            return Ok((grain, obu));
        }
        let grain = self.active.then(|| {
            *shown_existing += 1;
            FrameFilmGrain::new(0, gop::shown_grain_seed(*shown_existing))
        });
        Ok((grain, Vec::new()))
    }

    #[cold]
    #[inline(never)]
    fn select_slot(
        &mut self,
        source: &SourceFrame,
        original: Option<&SourceFrame>,
        chroma: PixelFormat,
        chroma_idc: ChromaFormatIdc,
        layers: (EmbeddedLayerId, TemporalLayerId),
        leading: bool,
    ) -> Result<(Option<u8>, Vec<u8>)> {
        let Some(model) = estimate_with_original(source, original, chroma, self.modes)? else {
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
        let best = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(slot, entry)| {
                let entry = entry.as_ref()?;
                if entry.mlayer.get() > mlayer.get()
                    || entry.tlayer.get() > tlayer.get()
                    || (!leading && entry.from_leading)
                {
                    return None;
                }
                let distance = model_distance(&model, &entry.model)?;
                Some((slot, distance))
            })
            .min_by(|&(slot_a, dist_a), &(slot_b, dist_b)| {
                dist_a.total_cmp(&dist_b).then_with(|| slot_a.cmp(&slot_b))
            });
        if let Some((slot, _)) = best {
            if let Some(entry) = self.slots[slot].as_mut() {
                entry.last_used = self.clock;
            }
            return Ok((slot as u8, Vec::new()));
        }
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
        .map_err(|source| Error::Coding {
            stage: "film grain",
            source: Box::new(source),
        })?;
        self.slots[usize::from(target)] = Some(SlotEntry {
            model,
            mlayer,
            tlayer,
            from_leading: leading,
            last_used: self.clock,
        });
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
